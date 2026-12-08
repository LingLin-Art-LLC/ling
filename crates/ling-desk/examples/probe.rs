//! A headless LingDesk end for scripted tests.
//!   probe host <dir>                              share a test picture; prints id, password, input
//!   probe view <dir> <id@addr> <password> [steps] steps: shot:<f.ppm> wait:<ms> click:<x>,<y>
//!                                                 (0..1) keys:<text> tap:<hex scancode> wheel:<n>
use ling_crypto::lw::identity::IdentityKey;
use ling_desk::engine::{Desk, Input, Io, PORT};
use ling_desk::{host::StdIo, keys};
use std::time::{Duration, Instant};

fn main() {
    std::thread::Builder::new().stack_size(32 << 20).spawn(run).unwrap().join().unwrap();
}

fn run() {
    let a: Vec<String> = std::env::args().collect();
    let mut io = StdIo::new(a[2].clone().into(), PORT);
    let key = match io.load("identity.key") {
        Some(f) => keys::open(&f, "").unwrap(),
        None => {
            let k = IdentityKey::generate();
            assert!(io.save("identity.key", &keys::seal(&k, "").unwrap()));
            k
        },
    };
    let mut d = Desk::new(key, "probe", &mut io);
    if a[1] == "host" {
        let px = |t: usize| (0..640 * 400).map(|i| if (i % 640) / 80 == t % 8 { 0xFF8000 } else { 0x2040A0 }).collect();
        io.fake = Some((640, 400, px(0)));
        d.host(true, &mut io).unwrap();
        println!("id {}\npassword {}", keys::show_id(d.id), d.password);
        let t = Instant::now();
        loop {
            io.fake = Some((640, 400, px(t.elapsed().as_secs() as usize)));
            d.tick(&mut io);
            for i in io.injected.drain(..) {
                println!("{i:?}");
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    let spin = |d: &mut Desk, io: &mut StdIo, ms: u64| {
        let t = Instant::now();
        while t.elapsed() < Duration::from_millis(ms) {
            d.tick(io);
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    d.connect(&a[3], &a[4], &mut io).unwrap();
    let t = Instant::now();
    while d.screen.seq == 0 {
        spin(&mut d, &mut io, 10);
        if !d.connecting() || t.elapsed() > Duration::from_secs(70) {
            println!("FAILED: {}", d.out_status);
            std::process::exit(1);
        }
    }
    println!("first picture after {} ms: {}x{}", t.elapsed().as_millis(), d.screen.w, d.screen.h);
    const ROWS: [(&str, u8); 4] = [("1234567890-=", 2), ("qwertyuiop[]", 0x10), ("asdfghjkl;'", 0x1E), ("zxcvbnm,./", 0x2C)];
    let tap = |d: &mut Desk, io: &mut StdIo, code: u8| {
        for down in [true, false] {
            d.send_input(Input::Key { code, ext: false, down });
        }
        spin(d, io, 60);
    };
    for s in &a[5..] {
        let (k, v) = s.split_once(':').unwrap();
        match k {
            "wait" => {
                let (n, t) = (d.screen.seq, Instant::now());
                spin(&mut d, &mut io, v.parse().unwrap());
                println!("{} pictures in {} ms", d.screen.seq - n, t.elapsed().as_millis());
            },
            "shot" => {
                let mut b = format!("P6 {} {} 255\n", d.screen.w, d.screen.h).into_bytes();
                b.extend(d.screen.px.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8]));
                std::fs::write(v, b).unwrap();
            },
            "click" => {
                let (x, y) = v.split_once(',').unwrap();
                let at = |s: &str| (s.parse::<f64>().unwrap() * 65535.0) as u16;
                for buttons in [0, 1, 0] {
                    d.send_input(Input::Mouse { x: at(x), y: at(y), buttons });
                }
                spin(&mut d, &mut io, 300);
            },
            "wheel" => d.send_input(Input::Wheel(v.parse().unwrap())),
            "tap" => tap(&mut d, &mut io, u8::from_str_radix(v, 16).unwrap()),
            "keys" => {
                for c in v.chars() {
                    let code = ROWS.iter().find_map(|(r, b)| r.find(c).map(|i| b + i as u8)).unwrap_or(0x39);
                    tap(&mut d, &mut io, code);
                }
            },
            _ => panic!("{s}"),
        }
    }
    println!("status: {}", d.out_status);
    d.hang_up(&mut io);
}
