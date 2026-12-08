//! Run a Dreamcast ELF or disc image headless:
//!   dc_probe game.(elf|cdi|gdi|cue) frames every out_prefix [button@frame,...]
//! Buttons 11-14 push the stick up/down/left/right; `button@frame+n` holds it n frames.
use ling_emu::dc::{is_disc_path, Dreamcast};
use ling_emu::Core;
#[path = "common/png_util.rs"]
mod png_util;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (frames, every): (u32, u32) = (a[2].parse().unwrap(), a[3].parse().unwrap());
    let mut dc = if is_disc_path(&a[1]) {
        Dreamcast::boot_disc(&a[1])
    } else {
        Dreamcast::boot_elf(&std::fs::read(&a[1]).unwrap())
    }
    .unwrap();
    let taps: Vec<(usize, u32, u32)> = a
        .get(5)
        .map(|t| t.split(',').map(|t| t.split_once('@').unwrap()).map(|(b, f)| {
            let (f, n) = f.split_once('+').unwrap_or((f, "6"));
            (b.parse().unwrap(), f.parse().unwrap(), n.parse().unwrap())
        }).collect())
        .unwrap_or_default();
    // LING_SAVE=file: load the save before running, store it afterwards
    let save = std::env::var("LING_SAVE").ok();
    if let Some(d) = save.as_ref().and_then(|p| std::fs::read(p).ok()) {
        dc.load_save(&d);
    }
    // runs unpaced, so playing it would only be noise
    // (LING_WAV=file records it instead)
    let wav = std::env::var("LING_WAV").ok();
    if wav.is_some() {
        ling_emu::audio::start_capture();
    } else {
        ling_emu::audio::set_muted(true);
    }
    let t0 = std::time::Instant::now();
    let mut peak = 0;
    let (mut sum, mut worst) = (0.0, 0f64);
    for f in 1..=frames {
        let down = |b: usize| taps.iter().any(|&(k, at, n)| k == b && f >= at && f < at + n);
        for b in 0..11 {
            dc.set_button(0, b, down(b));
        }
        let axis = |p, n| down(p) as i32 as f32 - down(n) as i32 as f32;
        dc.set_stick(0, axis(14, 13), axis(11, 12));
        let t = std::time::Instant::now();
        dc.run_frame();
        let t = t.elapsed().as_secs_f64() * 1000.0;
        (sum, worst) = (sum + t, t.max(worst));
        peak = peak.max(dc.peak);
        if f % every == 0 {
            println!("frame {f}: {:.1} ms average, {worst:.1} worst · {}", sum / every as f64, dc.status());
            (sum, worst) = (0.0, 0.0);
            let (fb, w, h) = dc.framebuffer();
            png_util::write_png(&format!("{}_{f}.png", a[4]), fb, w, h);
        }
    }
    if let (Some(p), Some(d)) = (&save, dc.take_save()) {
        println!("save written: {} bytes", d.len());
        std::fs::write(p, d).unwrap();
    }
    if let (Some(p), Some((rate, pcm))) = (wav, ling_emu::audio::take_capture()) {
        let n = pcm.len() as u32 * 4;
        let mut w = Vec::new();
        for part in [&b"RIFF"[..], &(n + 36).to_le_bytes(), b"WAVEfmt ", &16u32.to_le_bytes(), &[1, 0, 2, 0]] {
            w.extend_from_slice(part);
        }
        for part in [&rate.to_le_bytes()[..], &(rate * 4).to_le_bytes(), &[4, 0, 16, 0], b"data", &n.to_le_bytes()] {
            w.extend_from_slice(part);
        }
        w.extend(pcm.iter().flat_map(|s| [s.0.to_le_bytes(), s.1.to_le_bytes()].concat()));
        std::fs::write(p, w).unwrap();
    }
    let ms = |n: u128| n as f64 / 1e6 / frames as f64;
    let r = dc.bus.pvr.render_ns;
    println!(
        "{:.2} ms/frame (cpu+sound {:.2}, render {:.2}) · emulated {:.2} s · audio peak {peak}",
        t0.elapsed().as_secs_f64() * 1000.0 / frames as f64,
        ms(dc.cpu_ns - r),
        ms(r),
        dc.bus.now as f64 / 2e8
    );
    println!("pc {:08X} pr {:08X} sr {:08X} · {}", dc.cpu.pc, dc.cpu.pr, dc.cpu.sr, dc.status());
    println!("clipped samples {:.3} %", dc.bus.aica.clipped as f64 * 100.0 / (dc.bus.now as f64 / 2e8 * 44100.0));
    println!("unmapped {:08X?}", dc.bus.unmapped);
    println!("--- serial\n{}", String::from_utf8_lossy(&dc.bus.serial));
}
