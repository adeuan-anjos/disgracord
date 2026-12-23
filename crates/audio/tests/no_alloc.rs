//! Prova que o caminho de áudio não aloca depois da inicialização.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use disgracord_audio::capture::{CaptureConfig, CapturePipeline};
use disgracord_audio::chimes::Chime;
use disgracord_audio::codec::MAX_PACKET_BYTES;
use disgracord_audio::mixer::Mixer;
use disgracord_audio::sim::SpeechSynth;
use disgracord_audio::{BLOCK_SAMPLES, FRAME_SAMPLES};

struct Counting;

thread_local! {
    static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
}

// SAFETY: repassa tudo ao alocador do sistema; só conta as chamadas.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
        // SAFETY: mesmo contrato de quem chama.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: mesmo contrato de quem chama.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn audio_path_does_not_allocate_after_warm_up() {
    let mut pipeline = CapturePipeline::new(CaptureConfig::default()).unwrap();
    let mut mixer = Mixer::new();
    mixer.add_participant(1).unwrap();
    let mut synth = SpeechSynth::new(120.0, 1);
    let mut packet = [0u8; MAX_PACKET_BYTES];
    let (mut seq, mut warm) = (0u16, 0);

    for block in 0..3_000u32 {
        if block == 200 {
            warm = ALLOCATIONS.get();
            mixer.play_chime(Chime::Mute);
        }
        let mut mic = [0.0; BLOCK_SAMPLES];
        // Fala, pausa com DTX e mute, com perda de um pacote em vinte.
        synth.fill(&mut mic, block % 700 < 400);
        pipeline
            .process_block(&mic, None, block % 1_000 < 800, |frame| {
                let len = frame.payload.len();
                packet[..len].copy_from_slice(frame.payload);
                if seq % 20 != 19 {
                    let timestamp = frame.timestamp_offset();
                    mixer.push_packet(1, seq, timestamp, &packet[..len], u64::from(block) * 10_000);
                }
                seq += 1;
            })
            .unwrap();
        if block % 2 == 1 {
            mixer.mix(&mut [0.0; FRAME_SAMPLES]);
        }
    }

    assert_eq!(ALLOCATIONS.get() - warm, 0);
    assert!(mixer.stats(1).unwrap().fec_recovered > 0);
}
