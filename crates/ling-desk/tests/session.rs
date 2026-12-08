//! Two engines over real sockets on this machine: sign-in, approval, trust, picture, input.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ling_crypto::lw::identity::IdentityKey;
use ling_desk::engine::{Desk, Input, Io, CONTROL, VIEW};
use ling_desk::host::StdIo;
use ling_desk::keys::show_id;

struct End {
    d: Desk,
    io: StdIo,
}

fn dir(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("lingdesk-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    p
}

fn end(name: &str) -> End {
    let mut io = StdIo::new(dir(name), 0);
    io.fake = Some((320, 200, picture(0)));
    End { d: Desk::new(IdentityKey::generate(), name, &mut io), io }
}

fn picture(t: usize) -> Vec<u32> {
    (0..320 * 200).map(|i| if (i % 320) / 40 == t { 0xFF2010 } else { 0x103050 }).collect()
}

fn run(a: &mut End, b: &mut End, what: &str, done: impl Fn(&End, &End) -> bool) {
    let t = Instant::now();
    while !done(a, b) {
        assert!(t.elapsed() < Duration::from_secs(40), "{what}: viewer says '{}'", b.d.out_status);
        a.d.tick(&mut a.io);
        b.d.tick(&mut b.io);
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn dial(h: &End, v: &mut End, pass: &str) {
    let t = format!("{}@127.0.0.1:{}", show_id(h.d.id), h.io.local_port());
    v.d.connect(&t, pass, &mut v.io).unwrap();
}

fn big<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new().stack_size(32 << 20).spawn(f).unwrap().join().unwrap()
}

#[test]
fn password_trust_input_and_picture() {
    big(|| {
        let (mut h, mut v) = (end("host"), end("viewer"));
        h.d.host(true, &mut h.io).unwrap();

        // wrong password: refused, and the right one still works once
        dial(&h, &mut v, "nope");
        run(&mut h, &mut v, "refusal", |_, v| !v.d.connecting());
        assert_eq!(v.d.out_status, "Wrong password");
        assert!(h.d.guest().is_none());
        let pass = h.d.password.clone();
        dial(&h, &mut v, &pass);
        run(&mut h, &mut v, "first picture", |_, v| v.d.screen.seq > 0);
        assert_ne!(h.d.password, pass, "a password works once");
        assert_eq!(v.d.out_perm, CONTROL);

        // the picture is right, and follows
        h.io.fake = Some((320, 200, picture(5)));
        run(&mut h, &mut v, "second picture", |_, v| {
            let p = v.d.screen.px[100 * 320 + 220];
            v.d.screen.seq > 1 && (p >> 16 & 255) > 200 && (p & 255) < 60
        });
        assert_eq!((v.d.screen.w, v.d.screen.h), (320, 200));

        // input arrives in order; what is still held is released when the line drops
        v.d.send_input(Input::Mouse { x: 100, y: 65535, buttons: 1 });
        v.d.send_input(Input::Key { code: 0x1D, ext: true, down: true });
        v.d.send_input(Input::Wheel(-1));
        run(&mut h, &mut v, "input", |h, _| h.io.injected.len() == 3);
        assert_eq!(h.io.injected[0], Input::Mouse { x: 100, y: 65535, buttons: 1 });
        assert!(h.d.trust(v.d.id, &mut h.io));
        v.d.hang_up(&mut v.io);
        run(&mut h, &mut v, "hang up", |h, _| h.d.guest().is_none());
        assert_eq!(h.io.injected[3], Input::Key { code: 0x1D, ext: true, down: false });
        assert_eq!(h.io.injected[4], Input::Mouse { x: 100, y: 65535, buttons: 0 });

        // trusted now: no password, also after the host restarts from its files
        dial(&h, &mut v, "");
        run(&mut h, &mut v, "trusted", |_, v| v.d.watching());
        let saved = h.io.load("devices.bin").unwrap();
        let mut again = end("again");
        again.io.save("devices.bin", &saved);
        let d = Desk::new(IdentityKey::generate(), "again", &mut again.io);
        assert_eq!(d.devices.len(), 1);
        assert_eq!((d.devices[0].id, d.devices[0].perm, d.devices[0].name.as_str()), (v.d.id, CONTROL, "viewer"));

        // forgotten: out at once, and asked about next time
        h.d.forget(v.d.id, &mut h.io);
        run(&mut h, &mut v, "forget", |_, v| !v.d.connecting());
        dial(&h, &mut v, "");
        run(&mut h, &mut v, "ask", |h, _| h.d.guest().is_some_and(|g| g.0));
        assert!(!v.d.watching());
    });
}

#[test]
fn machine_list() {
    big(|| {
        let (mut h, mut v) = (end("den"), end("viewer5"));
        h.d.host(true, &mut h.io).unwrap();
        dial(&h, &mut v, "nope");
        run(&mut h, &mut v, "refusal", |_, v| !v.d.connecting());
        assert!(v.d.machines.is_empty(), "only devices that let us in");
        let pass = h.d.password.clone();
        dial(&h, &mut v, &pass);
        run(&mut h, &mut v, "in", |_, v| v.d.watching());
        let m = v.d.machines[0].clone();
        assert_eq!((m.id, m.name.as_str(), m.keyless), (h.d.id, "den", false));
        assert_eq!(m.addr, format!("127.0.0.1:{}", h.io.local_port()));
        // "Always allow" over there: no password from now on
        assert!(h.d.trust(v.d.id, &mut h.io));
        run(&mut h, &mut v, "keyless", |_, v| v.d.machines[0].keyless);

        // after a restart the id alone is enough
        v.d.hang_up(&mut v.io);
        run(&mut h, &mut v, "hang up", |h, _| h.d.guest().is_none());
        v.d = Desk::new(IdentityKey::generate(), "viewer5", &mut v.io);
        assert_eq!(v.d.machines.len(), 1);
        assert!(v.d.machines[0].keyless);
        // (a new key here, so the host does not trust it: the list must notice)
        v.d.connect(&show_id(h.d.id), "", &mut v.io).unwrap();
        run(&mut h, &mut v, "ask", |h, v| h.d.guest().is_some_and(|g| g.0) && !v.d.machines[0].keyless);
        h.d.decide(v.d.id, CONTROL, true, &mut h.io);
        run(&mut h, &mut v, "keyless again", |_, v| v.d.watching() && v.d.machines[0].keyless);
        assert_eq!(v.d.machines.len(), 1);
        v.d.drop_machine(h.d.id, &mut v.io);
        assert!(Desk::new(IdentityKey::generate(), "x", &mut v.io).machines.is_empty());
    });
}

#[test]
fn approval_view_only_and_impostor() {
    big(|| {
        let (mut h, mut v) = (end("host2"), end("viewer2"));
        h.d.host(true, &mut h.io).unwrap();
        dial(&h, &mut v, "");
        run(&mut h, &mut v, "ask", |h, _| h.d.guest().is_some_and(|g| g.0));
        h.d.decide(v.d.id + 1, CONTROL, true, &mut h.io); // a click for somebody else
        assert!(h.d.guest().unwrap().0);
        h.d.decide(v.d.id, VIEW, false, &mut h.io);
        run(&mut h, &mut v, "view only", |_, v| v.d.screen.seq > 0);
        assert_eq!(v.d.out_perm, VIEW);
        // a viewer that ignores its permission: the host drops the input
        v.d.out_perm = CONTROL;
        v.d.send_input(Input::Key { code: 0x1E, ext: false, down: true });
        h.io.fake = Some((320, 200, picture(3)));
        let seq = v.d.screen.seq;
        run(&mut h, &mut v, "after input", |_, v| v.d.screen.seq > seq);
        assert!(h.io.injected.is_empty());
        v.d.hang_up(&mut v.io);

        // another device answering for the id we want: never gets our login
        let mut evil = end("evil");
        evil.d.host(true, &mut evil.io).unwrap();
        for target in [h.d.id, 123_456_789_012] {
            // (a pinned id, then an unknown one)
            let t = format!("{}@127.0.0.1:{}", show_id(target), evil.io.local_port());
            let pass = evil.d.password.clone();
            v.d.connect(&t, &pass, &mut v.io).unwrap();
            run(&mut evil, &mut v, "impostor", |_, v| !v.d.connecting());
            assert!(v.d.out_status.starts_with("WARNING"), "{}", v.d.out_status);
            assert!(evil.d.guest().is_none());
            assert_eq!(evil.d.password, pass);
        }
    });
}

#[test]
fn guessing_locks_passwords() {
    big(|| {
        let (mut h, mut v) = (end("host3"), end("viewer3"));
        h.d.host(true, &mut h.io).unwrap();
        let first = h.d.password.clone();
        for _ in 0..5 {
            dial(&h, &mut v, "guess");
            run(&mut h, &mut v, "guess", |_, v| !v.d.connecting());
        }
        assert_ne!(h.d.password, first);
        let pass = h.d.password.clone();
        dial(&h, &mut v, &pass);
        run(&mut h, &mut v, "locked", |_, v| !v.d.connecting());
        assert!(v.d.out_status.starts_with("Too many"), "{}", v.d.out_status);
    });
}

#[test]
fn through_the_relay() {
    let mut relay = std::process::Command::new(env!("CARGO_BIN_EXE_lingdesk-relay")).arg("0").stdout(std::process::Stdio::piped()).spawn().unwrap();
    let mut line = String::new();
    BufReader::new(relay.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let port = line.trim().rsplit(' ').next().unwrap().to_string();
    let r = std::panic::catch_unwind(|| {
        big(move || {
            let (mut h, mut v) = (end("host4"), end("viewer4"));
            let addr = format!("127.0.0.1:{port}");
            v.d.set_relay(&addr, &mut v.io);
            // nobody there yet
            v.d.connect(&show_id(h.d.id), "x", &mut v.io).unwrap();
            run(&mut h, &mut v, "offline", |_, v| !v.d.connecting());
            assert_eq!(v.d.out_status, "That device is not online");
            h.d.set_relay(&addr, &mut h.io);
            h.d.host(true, &mut h.io).unwrap();
            // twice: the host must register a new line after each call
            for _ in 0..2 {
                run(&mut h, &mut v, "registered", |h, _| h.d.relay_up);
                let pass = h.d.password.clone();
                v.d.connect(&show_id(h.d.id), &pass, &mut v.io).unwrap();
                run(&mut h, &mut v, "relayed picture", |_, v| v.d.screen.seq > 0);
                v.d.hang_up(&mut v.io);
                run(&mut h, &mut v, "relayed hang up", |h, _| h.d.guest().is_none());
            }
        })
    });
    let _ = relay.kill();
    r.unwrap();
}
