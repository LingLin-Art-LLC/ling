//! The quick voice speaks, Whisper writes it down; and noise gives no text. Skipped without a model (LING_WHISPER_BIN or LingOS/dist-voice).
#![cfg(feature = "std")]
use ling_speech::{
    quick,
    simd::{self, Threads},
    stt::{resample, Error, Stt},
};

#[test]
fn voice_to_text() {
    let path = std::env::var("LING_WHISPER_BIN").unwrap_or(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../LingOS/dist-voice/whisper.bin").into());
    let Ok(bytes) = std::fs::read(&path) else {
        eprintln!("no {path}: skipped");
        return;
    };
    #[cfg(target_arch = "x86_64")]
    simd::detect();
    let stt = Stt::open(&bytes).unwrap();
    let pool = Threads::new(4);
    let say: Vec<f32> = quick::speak("Press escape to cancel.", &quick::Opts { rate: 170.0, ..Default::default() }).flatten().collect();
    let x = resample(&say, quick::RATE);
    let (text, lang) = stt.transcribe(&x, Some("en"), &pool, &mut || false).unwrap();
    assert!(text.to_lowercase().contains("escape to cancel") && lang == "en", "{text}");
    let mut s = 7u32;
    let mut noise = |a: f32| -> Vec<f32> {
        (0..48000)
            .map(|_| {
                s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                s as i32 as f32 / 2147483648.0 * a
            })
            .collect()
    };
    for a in [0.0, 0.003, 0.1] {
        assert_eq!(stt.transcribe(&noise(a), None, &pool, &mut || false).unwrap().0, "");
    }
    let mut n = 0;
    assert_eq!(
        stt.transcribe(&x, None, &pool, &mut || {
            n += 1;
            n > 20
        }),
        Err(Error::Aborted)
    );
    assert_eq!(stt.transcribe(&x, Some("xx"), &pool, &mut || false), Err(Error::Language));
}
