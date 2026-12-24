//! Simulação em tempo virtual: dois `Rtc` reais, com a fila de envio, o controle
//! de bitrate e o montador de verdade, ligados por um enlace com gargalo, pausas e
//! perda. Minutos de chamada cabem em milissegundos, sem sockets nem espera.
//!
//! `cargo test -p disgracord-net --lib screen::sim -- --nocapture` mostra as métricas.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use str0m::bwe::Bitrate;
use str0m::change::{SdpAnswer, SdpOffer};
use str0m::media::{Direction, KeyframeRequestKind, MediaKind, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::rtp::{RawPacket, RtpWrite};
use str0m::{Candidate, Event, Input, Output, Rtc};

use super::assembler::{Assembler, Packet};
use super::bitrate::{Action, BitrateConfig, BitrateController, Sample};
use super::keyframe::{KeyframeLimiter, KeyframeRequester};
use super::send_queue::SendQueue;
use super::transport::add_h264;
use super::viewer::repaired;
use super::{H264Profile, VideoFrame};

const MS: Duration = Duration::from_millis(1);

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// FIFO com gargalo, atraso fixo, pausas (Wi-Fi) e perda.
struct Link {
    rate: f64,
    delay: Duration,
    max_queue: Duration,
    free_at: Instant,
    /// (intervalo médio s, duração mín ms, duração máx ms)
    pauses: Option<(f64, f64, f64)>,
    next_pause: Instant,
    paused_until: Instant,
    /// Agregação do Wi-Fi: entrega em lotes a cada tanto.
    batch: Duration,
    flying: BTreeMap<(Instant, u64), Vec<u8>>,
    order: u64,
    origin: Instant,
    drops: u64,
    last_out: Instant,
    loss: f64,
}
impl Link {
    fn new(now: Instant, rate: f64, delay: Duration) -> Self {
        Self {
            rate,
            delay,
            max_queue: 200 * MS,
            free_at: now,
            pauses: None,
            next_pause: now + 3000 * MS,
            paused_until: now,
            batch: Duration::ZERO,
            flying: BTreeMap::new(),
            order: 0,
            origin: now,
            drops: 0,
            last_out: now,
            loss: 0.0,
        }
    }
    fn send(&mut self, now: Instant, data: Vec<u8>, rng: &mut Rng) {
        if let Some((every, lo, hi)) = self.pauses
            && now >= self.next_pause
        {
            self.paused_until =
                now + Duration::from_secs_f64((lo + (hi - lo) * rng.next()) / 1000.0);
            self.next_pause = now + Duration::from_secs_f64(-every * (1.0 - rng.next()).ln());
        }
        if data.len() > 300 && rng.next() < self.loss {
            return;
        }
        let start = self.free_at.max(now).max(self.paused_until);
        if start.saturating_duration_since(now) > self.max_queue {
            self.drops += 1;
            return;
        }
        self.free_at = start + Duration::from_secs_f64(data.len() as f64 * 8.0 / self.rate);
        let mut out = self.free_at;
        if !self.batch.is_zero() {
            let n = (out - self.origin).as_nanos() / self.batch.as_nanos() + 1;
            out = self.origin + Duration::from_nanos((n * self.batch.as_nanos()) as u64);
        }
        let out = (out + self.delay).max(self.last_out);
        self.last_out = out;
        self.order += 1;
        self.flying.insert((out, self.order), data);
    }
    fn next(&self) -> Option<Instant> {
        self.flying.keys().next().map(|k| k.0)
    }
    fn pop(&mut self, now: Instant) -> Option<Vec<u8>> {
        let key = *self.flying.keys().next()?;
        (key.0 <= now).then(|| self.flying.remove(&key).unwrap())
    }
}

struct Node {
    rtc: Rtc,
    addr: SocketAddr,
    peer: SocketAddr,
    timeout: Instant,
    events: Vec<Event>,
    out: Vec<Vec<u8>>,
}
impl Node {
    fn drain(&mut self, now: Instant) {
        let mut clock = now;
        let mut steps = 0;
        loop {
            match self.rtc.poll_output().unwrap() {
                Output::Timeout(at) if at <= clock + Duration::from_micros(2) && steps < 512 => {
                    steps += 1;
                    clock = clock.max(at);
                    self.rtc.handle_input(Input::Timeout(clock)).unwrap();
                }
                Output::Timeout(at) => {
                    self.timeout = at;
                    return;
                }
                Output::Transmit(t) => self.out.push(t.contents.to_vec()),
                Output::Event(e) => self.events.push(e),
            }
        }
    }
    fn advance(&mut self, now: Instant) {
        self.rtc.handle_input(Input::Timeout(now)).unwrap();
        self.drain(now);
    }
    fn receive(&mut self, now: Instant, data: &[u8]) {
        if let Ok(r) = Receive::new(Protocol::Udp, self.peer, self.addr, data) {
            let input = Input::Receive(now, r);
            if self.rtc.accepts(&input) {
                self.rtc.handle_input(input).unwrap();
                self.drain(now);
            }
        }
    }
}

fn pair(now: Instant, bwe: Option<u32>, all_profiles: bool) -> (Node, Node, Mid) {
    let (a, b): (SocketAddr, SocketAddr) = (
        "10.0.0.1:1000".parse().unwrap(),
        "10.0.0.2:2000".parse().unwrap(),
    );
    let profiles = [
        H264Profile::High,
        H264Profile::ConstrainedHigh,
        H264Profile::ConstrainedBaseline,
    ];
    let mut config = Rtc::builder().set_rtp_mode(true).clear_codecs();
    if let Some(b) = bwe {
        config = config
            .enable_bwe(Some(Bitrate::bps(b.into())))
            .set_bwe_smoothing(false);
    }
    add_h264(config.codec_config(), &profiles);
    let mut tx = config.set_stats_interval(Some(500 * MS)).build(now);
    let mut config = Rtc::builder().set_rtp_mode(true).clear_codecs();
    if !all_profiles {
        config = config.set_ice_lite(true);
    }
    config = config.enable_raw_packets(all_profiles);
    add_h264(config.codec_config(), &profiles);
    let mut rx = config.set_stats_interval(Some(500 * MS)).build(now);
    tx.add_local_candidate(Candidate::host(a, "udp").unwrap());
    rx.add_local_candidate(Candidate::host(b, "udp").unwrap());
    let mut api = tx.sdp_api();
    let mid = api.add_media(MediaKind::Video, Direction::SendOnly, None, None, None);
    let (offer, pending) = api.apply().unwrap();
    let answer = rx
        .sdp_api()
        .accept_offer(SdpOffer::from_sdp_string(&offer.to_sdp_string()).unwrap())
        .unwrap();
    tx.sdp_api()
        .accept_answer(
            pending,
            SdpAnswer::from_sdp_string(&answer.to_sdp_string()).unwrap(),
        )
        .unwrap();
    if let Some(s) = tx.direct_api().stream_tx_by_mid(mid, None) {
        s.set_unpaced(true);
    }
    let node = |rtc, addr, peer| Node {
        rtc,
        addr,
        peer,
        timeout: now,
        events: vec![],
        out: vec![],
    };
    (node(tx, a, b), node(rx, b, a), mid)
}

struct Sim {
    start: Instant,
    now: Instant,
    tx: Node,
    rx: Node,
    mid: Mid,
    pt: Pt,
    up: Link,
    down: Link,
    queue: SendQueue,
    controller: BitrateController,
    connected: bool,
    seq: u64,
    index: u64,
    next_frame: Instant,
    limiter: KeyframeLimiter,
    requester: KeyframeRequester,
    newest: Option<(u64, u64)>,
    last_bytes: u64,
    rng: Rng,
    assembler: Assembler,
    /// tamanho do quadro em bytes dado o alvo atual
    content: fn(f64, u32, &mut Rng) -> usize,
    /// (instante, alvo novo)
    log: Vec<(f64, u32)>,
    drop_every: Option<Duration>,
    next_drop: Instant,
    injected: u64,
    frames: Vec<(u64, bool, bool)>,
    interrupted_ms: f64,
    last_frame_at: Option<Instant>,
    plis: u64,
    keyframes: u64,
    delays: Vec<(f64, f64)>,
    capacity: Option<fn(f64) -> f64>,
}

impl Sim {
    fn new(
        bwe: bool,
        up: impl Fn(Instant) -> Link,
        down: impl Fn(Instant) -> Link,
        content: fn(f64, u32, &mut Rng) -> usize,
    ) -> Self {
        let now = Instant::now();
        // Sem estimador o alvo não sai da partida (40%): aqui, os 8 Mbps plenos.
        let config = if bwe {
            BitrateConfig::default()
        } else {
            BitrateConfig {
                target: 20_000_000,
                floor: 2_500_000,
            }
        };
        let controller = BitrateController::new(config);
        let (tx, rx, mid) = pair(now, bwe.then_some(controller.current()), !bwe);
        let pt = tx.rtc.codec_config().params()[0].pt();
        let mut sim = Self {
            start: now,
            now,
            tx,
            rx,
            mid,
            pt,
            up: up(now),
            down: down(now),
            queue: SendQueue::new(now, controller.current()),
            controller,
            connected: false,
            seq: 1,
            index: 0,
            next_frame: now,
            limiter: KeyframeLimiter::default(),
            requester: KeyframeRequester::default(),
            newest: None,
            last_bytes: 0,
            rng: Rng(0x9E3779B97F4A7C15),
            assembler: Assembler::default(),
            content,
            log: vec![],
            drop_every: None,
            next_drop: now + 3000 * MS,
            injected: 0,
            frames: vec![],
            interrupted_ms: 0.0,
            last_frame_at: None,
            plis: 0,
            keyframes: 0,
            delays: vec![],
            capacity: None,
        };
        if bwe {
            sim.apply();
        }
        sim
    }
    fn apply(&mut self) {
        self.queue.set_bitrate(self.controller.current());
        let desired = u64::from(self.controller.wanted()) / 2;
        self.tx
            .rtc
            .bwe()
            .set_bitrate(Bitrate::ZERO, Bitrate::bps(desired));
    }
    fn t(&self) -> f64 {
        (self.now - self.start).as_secs_f64()
    }

    fn run(&mut self, seconds: f64) {
        let end = self.now + Duration::from_secs_f64(seconds);
        while self.now < end {
            let next = [
                Some(self.tx.timeout),
                Some(self.rx.timeout),
                self.up.next(),
                self.down.next(),
                self.queue.deadline(),
                Some(self.next_frame),
                self.assembler.deadline(self.now),
                Some(end),
            ]
            .into_iter()
            .flatten()
            .min()
            .unwrap();
            self.now = next.max(self.now + Duration::from_micros(50));
            if let Some(c) = self.capacity {
                self.up.rate = c(self.t());
            }
            self.delays.push((
                self.t(),
                self.up
                    .free_at
                    .saturating_duration_since(self.now)
                    .as_secs_f64()
                    * 1000.0,
            ));
            let now = self.now;
            while let Some(d) = self.up.pop(now) {
                self.rx.receive(now, &d);
            }
            while let Some(d) = self.down.pop(now) {
                self.tx.receive(now, &d);
            }
            if now >= self.rx.timeout {
                self.rx.advance(now);
            }
            if now >= self.tx.timeout {
                self.tx.advance(now);
            }
            self.sender(now);
            self.receiver(now);
            for d in std::mem::take(&mut self.tx.out) {
                let rtp = d.len() > 300
                    && (128..192).contains(&d[0])
                    && !(64..96).contains(&(d[1] & 0x7f));
                if rtp && self.drop_every.is_some_and(|_| now >= self.next_drop) {
                    self.next_drop = now + self.drop_every.unwrap();
                    self.injected += 1;
                    continue;
                }
                self.up.send(now, d, &mut self.rng);
            }
            for d in std::mem::take(&mut self.rx.out) {
                self.down.send(now, d, &mut self.rng);
            }
        }
    }

    fn sender(&mut self, now: Instant) {
        for e in std::mem::take(&mut self.tx.events) {
            match e {
                Event::Connected => {
                    self.connected = true;
                    self.next_frame = now;
                }
                Event::KeyframeRequest(_) => {
                    self.limiter.request();
                    self.plis += 1;
                }
                Event::PeerStats(s) if self.connected => {
                    let sent = ((s.bytes_tx - self.last_bytes) * 16) as u32;
                    self.last_bytes = s.bytes_tx;
                    let sample = Sample {
                        estimate: s.bwe_tx.map(|b| b.as_u64() as u32),
                        loss: s.egress_loss_fraction,
                        sent,
                    };
                    match sample
                        .estimate
                        .and_then(|_| self.controller.observe(now, sample))
                    {
                        Some(Action::Target(target)) => {
                            self.log.push((self.t(), target));
                            self.apply();
                        }
                        Some(Action::ResetEstimate) => {
                            let current = Bitrate::bps(self.controller.current().into());
                            self.tx.rtc.bwe().reset(current);
                        }
                        None => {}
                    }
                }
                _ => {}
            }
        }
        if now >= self.next_frame {
            self.next_frame += Duration::from_nanos(16_666_667);
            if self.connected {
                if self.queue.needs_keyframe() {
                    self.limiter.request();
                }
                let key = self.limiter.poll(now);
                self.keyframes += u64::from(key);
                let mut size =
                    (self.content)(self.t(), self.controller.current(), &mut self.rng).max(60);
                if key {
                    size = (self.controller.current() as usize / 8 / 60 * 5).max(size);
                }
                let mut data = if key {
                    vec![
                        0, 0, 0, 1, 0x67, 0x64, 0, 0x2a, 0xac, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0, 0,
                        0, 1, 0x65,
                    ]
                } else {
                    vec![0, 0, 0, 1, 0x41]
                };
                data.extend((0..8).map(|i| ((self.index >> (7 * i)) as u8 & 0x7f) | 0x80));
                data.resize(size.max(data.len()), 0x55);
                self.index += 1;
                self.queue.push(
                    &VideoFrame {
                        data,
                        captured_at: now,
                        keyframe: key,
                    },
                    now,
                );
                if key {
                    self.limiter.satisfied();
                }
            }
        }
        let mut wrote = false;
        while let Some(p) = self.queue.pop(now) {
            let time = ((p.captured_at - self.start).as_nanos() * 90_000 / 1_000_000_000) as u32;
            let mut api = self.tx.rtc.direct_api();
            let s = api.stream_tx_by_mid(self.mid, None).unwrap();
            s.write_rtp(
                RtpWrite::new(self.pt, self.seq.into(), time, p.captured_at, p.payload)
                    .marker(p.marker)
                    .nackable(true),
            );
            self.seq += 1;
            wrote = true;
        }
        if wrote {
            self.tx.advance(now);
        }
    }

    fn receiver(&mut self, now: Instant) {
        for e in std::mem::take(&mut self.rx.events) {
            match e {
                Event::RtpPacket(p) => {
                    self.newest = self.newest.max(Some((*p.seq_no, p.time.numer())));
                    self.assembler.push(Packet {
                        seq: *p.seq_no,
                        time: p.time.numer(),
                        marker: p.header.marker,
                        payload: p.payload,
                        arrival: now,
                    });
                }
                Event::RawPacket(raw) => {
                    if let RawPacket::RtpRx(h, data) = *raw
                        && let Some(packet) = repaired(&self.rx.rtc, self.newest, &h, &data, now)
                    {
                        self.assembler.push(packet);
                    }
                }
                Event::PeerStats(s) => {
                    if let Some(r) = super::publisher::round_trip(&s) {
                        self.assembler.set_rtt(r);
                    }
                }
                _ => {}
            }
        }
        while let Some(f) = self.assembler.pop(now) {
            if let Some(last) = self.last_frame_at {
                let gap = (now - last).as_secs_f64() * 1000.0;
                if gap > 100.0 {
                    self.interrupted_ms += gap;
                }
            }
            self.last_frame_at = Some(now);
            if f.keyframe {
                self.requester.satisfied();
            }
            self.frames.push((f.time, f.contiguous, f.keyframe));
        }
        if self.connected && self.assembler.wants_keyframe(now) {
            self.requester.request(now);
        }
        if self.requester.poll(now) {
            let mut api = self.rx.rtc.direct_api();
            if let Some(s) = api.stream_rx_by_mid(self.mid, None) {
                s.request_keyframe(KeyframeRequestKind::Pli);
                self.rx.advance(now);
            } else {
                self.requester.retry_at(now + 50 * MS);
            }
        }
    }
    fn broken(&self) -> usize {
        self.frames.iter().skip(1).filter(|f| !f.1).count()
    }
}

fn cbr(_: f64, target: u32, rng: &mut Rng) -> usize {
    (target as f64 / 480.0 * (0.8 + 0.4 * rng.next())) as usize
}
fn still(_: f64, _: u32, rng: &mut Rng) -> usize {
    (250.0 + 200.0 * rng.next()) as usize
}

struct Outcome {
    /// Mudanças de alvo depois da partida (30 s).
    changes: usize,
    /// Instante em que o alvo chegou ao máximo.
    full_at: Option<f64>,
    /// Segundos com a fila do gargalo acima de 50 ms: na partida e depois dela.
    queued: (f64, f64),
}

/// Publica por `seconds` através de `up` e resume o que a chamada sentiria.
fn publish(
    name: &str,
    seconds: f64,
    up: impl Fn(Instant) -> Link,
    content: fn(f64, u32, &mut Rng) -> usize,
    capacity: Option<fn(f64) -> f64>,
) -> Outcome {
    let mut sim = Sim::new(true, up, |now| Link::new(now, 100e6, 10 * MS), content);
    sim.capacity = capacity;
    sim.run(seconds);
    let mut queued = (0.0, 0.0);
    let mut worst: f64 = 0.0;
    for w in sim.delays.windows(2) {
        worst = worst.max(w[0].1);
        if w[0].1 > 50.0 {
            *(if w[0].0 < 30.0 {
                &mut queued.0
            } else {
                &mut queued.1
            }) += w[1].0 - w[0].0;
        }
    }
    let log: Vec<_> = sim
        .log
        .iter()
        .map(|(t, target)| format!("{t:.0}s:{:.1}", f64::from(*target) / 1e6))
        .collect();
    println!(
        "{name}: {} mudanças, fila > 50 ms por {:.1}+{:.1} s, máx {worst:.0} ms, {} descartes, {:.0} ms parada [{}]",
        sim.log.len(),
        queued.0,
        queued.1,
        sim.up.drops,
        sim.interrupted_ms,
        log.join(" ")
    );
    Outcome {
        changes: sim.log.iter().filter(|(t, _)| *t > 30.0).count(),
        full_at: sim
            .log
            .iter()
            .find(|(_, target)| *target == 8_000_000)
            .map(|(t, _)| *t),
        queued,
    }
}

fn bottleneck(rate: f64, queue_ms: u64) -> impl Fn(Instant) -> Link {
    move |now| {
        let mut link = Link::new(now, rate, 10 * MS);
        link.max_queue = Duration::from_millis(queue_ms);
        link
    }
}

fn wifi(every: f64, lo: f64, hi: f64) -> impl Fn(Instant) -> Link {
    move |now| {
        let mut link = Link::new(now, 80e6, 10 * MS);
        link.pauses = Some((every, lo, hi));
        link.batch = 4 * MS;
        link
    }
}

#[test]
fn bitrate_settles_below_a_bottleneck_without_filling_its_queue() {
    for (name, rate, queue) in [
        ("6M, 200 ms", 6e6, 200),
        ("6M, 1 s", 6e6, 1_000),
        ("3,5M, 300 ms", 3.5e6, 300),
    ] {
        let out = publish(name, 400.0, bottleneck(rate, queue), cbr, None);
        assert!(out.changes <= 6, "{name}: {} mudanças", out.changes);
        assert!(out.queued.1 < 3.0, "{name}: fila por {} s", out.queued.1);
    }
}

#[test]
fn bitrate_reaches_the_target_and_stays_on_a_capable_link() {
    let check = |name: &str, out: Outcome| {
        assert_eq!(out.changes, 0, "{name}");
        assert!(
            out.full_at.is_some_and(|t| t < 6.0),
            "{name}: {:?}",
            out.full_at
        );
    };
    check("9M", publish("9M", 200.0, bottleneck(9e6, 200), cbr, None));
    check(
        "Wi-Fi",
        publish(
            "Wi-Fi 50-120 ms/10 s",
            200.0,
            wifi(10.0, 50.0, 120.0),
            cbr,
            None,
        ),
    );
    // O GCC desaba ao estimar a partir de uma tela parada.
    check(
        "parada",
        publish(
            "Wi-Fi 50-120 ms/10 s, tela parada",
            300.0,
            wifi(10.0, 50.0, 120.0),
            still,
            None,
        ),
    );
}

#[test]
fn late_retransmissions_still_repair_the_video() {
    for rtt in [80, 120] {
        let link = |now| Link::new(now, 100e6, Duration::from_micros(rtt * 500));
        let mut sim = Sim::new(false, link, link, cbr);
        sim.drop_every = Some(1_000 * MS);
        sim.run(30.0);
        println!(
            "RTT {rtt} ms: {} perdas, {} quebras, {} PLIs",
            sim.injected,
            sim.broken(),
            sim.plis
        );
        assert!(sim.injected > 20);
        assert_eq!(sim.broken(), 0, "RTT {rtt} ms");
    }
}

/// Ninguém reduz o bitrate por um espectador fraco; ele só não pode inundar o
/// encoder de pedidos.
#[test]
fn weak_viewer_does_not_flood_the_encoder() {
    let mut sim = Sim::new(
        false,
        bottleneck(3.5e6, 150),
        |now| Link::new(now, 50e6, 10 * MS),
        cbr,
    );
    sim.run(60.0);
    println!(
        "descida 3,5M: {} PLIs, {} quadros-chave, {} pedidos, perda {:.2}",
        sim.plis,
        sim.keyframes,
        sim.requester.attempts(),
        sim.assembler.missing()
    );
    assert!(sim.keyframes <= 25, "{}", sim.keyframes);
    assert!(sim.assembler.missing() > 0.01);
}

/// Todos os cenários da auditoria. Leva mais tempo: só para comparar mudanças.
#[test]
#[ignore = "medição, não verificação"]
fn full_report() {
    for (name, rate, queue) in [
        ("12M", 12e6, 200),
        ("9M", 9e6, 200),
        ("7M", 7e6, 200),
        ("6M/200", 6e6, 200),
        ("6M/1000", 6e6, 1_000),
        ("5M", 5e6, 300),
        ("3,5M", 3.5e6, 300),
    ] {
        publish(name, 400.0, bottleneck(rate, queue), cbr, None);
    }
    publish(
        "30M que cai a 4M por 3 s a cada 60 s",
        400.0,
        bottleneck(30e6, 300),
        cbr,
        Some(|t| if t % 60.0 > 57.0 { 4e6 } else { 30e6 }),
    );
    for (every, lo, hi) in [(5.0, 20.0, 60.0), (10.0, 50.0, 120.0), (30.0, 50.0, 120.0)] {
        for (name, content) in [
            ("cheia", cbr as fn(f64, u32, &mut Rng) -> usize),
            ("parada", still),
        ] {
            publish(
                &format!("Wi-Fi {lo}-{hi} ms/{every} s, {name}"),
                300.0,
                wifi(every, lo, hi),
                content,
                None,
            );
        }
    }
    for rtt in [20, 40, 60, 80, 100, 120, 150] {
        let link = |now| Link::new(now, 100e6, Duration::from_micros(rtt * 500));
        let mut sim = Sim::new(false, link, link, cbr);
        sim.drop_every = Some(2_000 * MS);
        sim.run(123.0);
        // A mesma perda dentro de quadros-chave.
        let mut key = Sim::new(false, link, link, cbr);
        key.run(3.0);
        for _ in 0..40 {
            key.limiter = KeyframeLimiter::default();
            key.limiter.request();
            key.drop_every = Some(100_000 * MS);
            key.next_drop = key.next_frame + 10 * MS;
            key.run(2.0);
        }
        println!(
            "RTT {rtt} ms: {} quebras em {} perdas; em quadro-chave, {} em {}",
            sim.broken(),
            sim.injected,
            key.broken(),
            key.injected
        );
    }
    for (loss, rtt) in [
        (0.002, 40),
        (0.01, 20),
        (0.01, 40),
        (0.01, 60),
        (0.02, 40),
        (0.02, 60),
    ] {
        let up = |now| {
            let mut l = Link::new(now, 100e6, Duration::from_micros(rtt * 500));
            l.loss = loss;
            l
        };
        let mut sim = Sim::new(
            false,
            up,
            |now| Link::new(now, 100e6, Duration::from_micros(rtt * 500)),
            cbr,
        );
        sim.run(120.0);
        println!(
            "perda {:.1}%, RTT {rtt} ms: {} PLIs/min, {:.1}% dos quadros não mostrados",
            loss * 100.0,
            sim.plis / 2,
            100.0 * (1.0 - sim.frames.len() as f64 / sim.index as f64)
        );
    }
    for rate in [6e6, 7.5e6, 12e6] {
        let mut sim = Sim::new(
            false,
            bottleneck(rate, 150),
            |now| Link::new(now, 50e6, 10 * MS),
            cbr,
        );
        sim.run(60.0);
        println!(
            "descida {:.1}M: {} PLIs, {} quadros-chave em 60 s, {} quadros de {}",
            rate / 1e6,
            sim.plis,
            sim.keyframes,
            sim.frames.len(),
            sim.index
        );
    }
}
