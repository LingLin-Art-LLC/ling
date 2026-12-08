//! lingdesk-relay [port]: lets two devices that cannot reach each other directly
//! meet by id. It copies encrypted bytes and cannot read or change a session;
//! a device must sign with its key to wait under its id.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ling_desk::engine::RELAY_PORT;
use ling_desk::{keys, proto};

/// Connections at once: in all, and from one address.
const MAX: usize = 1000;
const MAX_IP: usize = 16;

#[derive(Default)]
struct State {
    waiting: HashMap<u64, TcpStream>,
    per_ip: HashMap<IpAddr, usize>,
    total: usize,
}

type Shared = Arc<Mutex<State>>;

fn main() -> io::Result<()> {
    let port = std::env::args().nth(1).and_then(|p| p.parse().ok()).unwrap_or(RELAY_PORT);
    let l = TcpListener::bind(("0.0.0.0", port))?;
    println!("lingdesk-relay: port {}", l.local_addr()?.port());
    let st = Shared::default();
    let pings = st.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(15));
        // a line that cannot take one byte is gone
        pings.lock().unwrap().waiting.retain(|_, s| s.write_all(b"P").is_ok());
    });
    for s in l.incoming() {
        let Ok(s) = s else { continue };
        let Ok(ip) = s.peer_addr().map(|a| a.ip()) else { continue };
        {
            let mut g = st.lock().unwrap();
            if g.total >= MAX || g.per_ip.get(&ip).is_some_and(|n| *n >= MAX_IP) {
                continue;
            }
            g.total += 1;
            *g.per_ip.entry(ip).or_default() += 1;
        }
        let st2 = st.clone();
        let t = std::thread::Builder::new().stack_size(8 << 20).spawn(move || {
            let _ = serve(s, &st2);
            release(&st2, ip);
        });
        if t.is_err() {
            release(&st, ip);
        }
    }
    Ok(())
}

fn release(st: &Shared, ip: IpAddr) {
    let mut g = st.lock().unwrap();
    g.total -= 1;
    if let Some(n) = g.per_ip.get_mut(&ip) {
        *n -= 1;
        if *n == 0 {
            g.per_ip.remove(&ip);
        }
    }
}

fn serve(mut s: TcpStream, st: &Shared) -> io::Result<()> {
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(Duration::from_secs(15)))?;
    s.set_write_timeout(Some(Duration::from_secs(15)))?;
    let mut kind = [0u8; 5];
    s.read_exact(&mut kind)?;
    if &kind == proto::RELAY_HOST {
        let nonce = ling_crypto::rng::random_bytes::<32>();
        s.write_all(&nonce)?;
        let mut b = vec![0u8; proto::RELAY_REG];
        s.read_exact(&mut b)?;
        let Ok(pk) = proto::relay_check(&b, &nonce) else { return Ok(()) };
        let id = keys::device_id(&pk);
        s.write_all(b"K")?;
        let mine = s.try_clone()?;
        // a newer line for the same device replaces the old one
        if let Some(old) = st.lock().unwrap().waiting.insert(id, mine) {
            let _ = old.shutdown(Shutdown::Both);
        }
        // wait here, counted, until the line closes or a viewer takes it over
        s.set_read_timeout(Some(Duration::from_secs(1)))?;
        let me = s.peer_addr()?;
        loop {
            let waiting = st.lock().unwrap().waiting.get(&id).and_then(|w| w.peer_addr().ok()) == Some(me);
            if !waiting {
                return Ok(());
            }
            match s.peek(&mut [0u8; 1]) {
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {},
                // closed, or talking before it was called
                _ => {
                    let mut g = st.lock().unwrap();
                    if g.waiting.get(&id).and_then(|w| w.peer_addr().ok()) == Some(me) {
                        g.waiting.remove(&id);
                        return Ok(());
                    }
                },
            }
        }
    }
    if &kind == proto::RELAY_VIEW {
        let mut id = [0u8; 8];
        s.read_exact(&mut id)?;
        let host = st.lock().unwrap().waiting.remove(&u64::from_le_bytes(id));
        let Some(mut host) = host else { return s.write_all(b"N") };
        host.write_all(b"G")?;
        s.write_all(b"G")?;
        // both ends ping every 3 s
        let idle = Some(Duration::from_secs(60));
        s.set_read_timeout(idle)?;
        host.set_read_timeout(idle)?;
        let (mut s2, mut h2) = (s.try_clone()?, host.try_clone()?);
        let back = std::thread::spawn(move || copy(&mut h2, &mut s2));
        copy(&mut s, &mut host);
        let _ = back.join();
    }
    Ok(())
}

fn copy(from: &mut TcpStream, to: &mut TcpStream) {
    let _ = io::copy(from, to);
    let _ = from.shutdown(Shutdown::Both);
    let _ = to.shutdown(Shutdown::Both);
}
