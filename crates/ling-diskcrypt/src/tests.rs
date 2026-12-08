//! Host tests: known-answer vectors, formats, and power cuts at random
//! points (memdev keeps any subset/order of unflushed sector writes).

use crate::header::*;
use crate::layout::*;
use crate::memdev::MemDev;
use crate::volume::*;
use crate::*;
use std::vec;
use std::vec::Vec;

#[path = "kat.rs"]
mod kat;

fn hexd(s: &str) -> Vec<u8> {
    (0..s.len() / 2).map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap()).collect()
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn fill(&mut self, b: &mut [u8]) {
        for c in b.chunks_mut(8) {
            let v = self.next().to_le_bytes();
            c.copy_from_slice(&v[..c.len()]);
        }
    }
}

// ── AES-256-GCM-SIV ──────────────────────────────────────────────────────

#[test]
fn siv_known_answers() {
    // RFC 8452 C.2 (the first three) + OpenSSL-generated vectors
    for (k, n, a, p, r) in kat::KATS {
        let key: [u8; 32] = hexd(k).try_into().unwrap();
        let nonce: [u8; 12] = hexd(n).try_into().unwrap();
        let aad = hexd(a);
        let mut buf = hexd(p);
        let tag = siv::Siv::new(&key).seal(&nonce, &aad, &mut buf);
        let mut got = buf.clone();
        got.extend_from_slice(&tag);
        assert_eq!(got, hexd(r), "vector key {k}");
        let mut back = vec![0u8; buf.len()];
        assert!(siv::Siv::new(&key).open_to(&nonce, &aad, &buf, &tag, &mut back));
        assert_eq!(back, hexd(p));
    }
    assert_eq!(kat::KATS[0].4, "07f5f4169bbf55a8400cd47ea6fd400f"); // RFC 8452 C.2 #1
}

#[test]
fn siv_rejects_any_flip() {
    let s = siv::Siv::new(&[7u8; 32]);
    let mut b = [0x5au8; 512];
    let tag = s.seal(&[1u8; 12], b"aad", &mut b);
    for i in [0usize, 100, 511] {
        let mut c = b;
        c[i] ^= 1;
        let mut out = [0u8; 512];
        assert!(!s.open_to(&[1u8; 12], b"aad", &c, &tag, &mut out));
        assert!(out.iter().all(|&x| x == 0), "no unauthenticated plaintext leaks out");
    }
    let mut out = [0u8; 512];
    assert!(!s.open_to(&[2u8; 12], b"aad", &b, &tag, &mut out), "another sector number");
    assert!(!s.open_to(&[1u8; 12], b"aaD", &b, &tag, &mut out), "another drive id");
}

// ── layout ───────────────────────────────────────────────────────────────

#[test]
fn layout_fits_everywhere() {
    for n in [65536u64, 131072, 1048576, 2_000_000, 1_426_063_360 /* 680 GiB */] {
        let l = Layout::for_region(n).unwrap();
        assert_eq!(l.l % CHUNK, 0);
        assert!(l.tags + l.tag_sectors <= l.progress);
        assert!(l.progress + PROGRESS_SECTORS <= l.conv && l.conv + CONV_SECTORS <= l.journal);
        assert!(l.journal + JOURNAL_SECTORS <= l.aux && l.aux + AUX_SECTORS <= l.hdr[2]);
        assert_eq!(l.hdr[3] + HDR_SECTORS, n);
        assert!(l.tag_sectors * 32 >= l.l);
        let pct = l.overhead() as f64 * 100.0 / n as f64;
        if n > 10_000_000 {
            assert!(pct < 4.0, "overhead {pct}% at {n}");
        }
        std::println!("region {n}: logical {} overhead {:.2}%", l.l, pct);
    }
    assert!(Layout::for_region(1000).is_none());
}

// ── header + slots ───────────────────────────────────────────────────────

fn test_header(lay: &Layout, dk: &[u8; 32]) -> Header {
    let mut h = Header::new([9u8; 16], lay, "TEST", 0);
    h.put_slot(Slot::user("live", &[1u8; 32], &h.uuid.clone(), [2u8; 16], dk));
    h
}

#[test]
fn header_copies_and_generations() {
    let n = 65536;
    let lay = Layout::for_region(n).unwrap();
    let mut dev = MemDev::new(n, 1);
    let dk = [3u8; 32];
    let mut h = test_header(&lay, &dk);
    h.sign(&VolumeKeys::derive(&dk, &h.uuid).sign);
    write_header(&mut dev, &lay, &h).unwrap();
    let f = read_header(&mut dev, n).unwrap().unwrap();
    assert_eq!(f.header, h);
    assert_eq!(f.good, [true; 4]);
    assert!(f.header.verify_signature(&VolumeKeys::derive(&dk, &h.uuid).sign));
    assert!(!f.header.verify_signature(&VolumeKeys::derive(&[4u8; 32], &h.uuid).sign));
    // a torn first copy of generation 2: generation 1 still wins
    let mut h2 = h.clone();
    h2.generation = 2;
    let mut b = h2.encode().unwrap();
    b[5000] ^= 0xFF;
    dev.write(lay.hdr[0], &b).unwrap();
    let f = read_header(&mut dev, n).unwrap().unwrap();
    assert_eq!(f.header.generation, 1);
    assert_eq!(f.good, [false, true, true, true]);
    // a whole first copy of generation 2 (power cut right after it): 2 wins
    dev.write(lay.hdr[0], &h2.encode().unwrap()).unwrap();
    assert_eq!(read_header(&mut dev, n).unwrap().unwrap().header.generation, 2);
    // three copies destroyed: the fourth is enough
    for i in 0..3 {
        dev.write(lay.hdr[i], &vec![0u8; HDR_BYTES]).unwrap();
    }
    assert_eq!(read_header(&mut dev, n).unwrap().unwrap().header.generation, 1);
}

#[test]
fn key_slots() {
    let lay = Layout::for_region(65536).unwrap();
    let dk = [0x42u8; 32];
    let master = [0x11u8; 32];
    let mut h = Header::new([5u8; 16], &lay, "X", 0);
    let uuid = h.uuid;
    h.put_slot(Slot::user("alice", &master, &uuid, [1u8; 16], &dk));
    assert_eq!(h.open_with_master("alice", &master), Some(dk));
    assert_eq!(h.open_with_master("alice", &[0x12u8; 32]), None);
    assert_eq!(h.open_with_master("bob", &master), None);
    // an admin grant to bob's keyring public key (no password needed)
    let bob_seed = user_kem_seed(&[0x22u8; 32]);
    let ek = kem_public(&bob_seed);
    assert_eq!(ek.len(), KEM_EK_LEN);
    h.put_slot(Slot::kem(SlotKind::Kem, "bob", &ek, [7u8; 32], &uuid, [3u8; 16], &dk).unwrap());
    assert_eq!(h.open_with_kem(SlotKind::Kem, Some("bob"), &bob_seed), Some(dk));
    assert_eq!(h.open_with_kem(SlotKind::Kem, Some("bob"), &user_kem_seed(&[0x23u8; 32])), None);
    // the recovery code
    let code = [0xA5u8; 32];
    let text = recovery::encode(&code);
    assert_eq!(text.replace('-', "").len(), 55);
    assert_eq!(recovery::decode(&text), Some(code));
    assert_eq!(recovery::decode(&text.to_lowercase().replace('1', "l")), Some(code));
    let mut bad = text.clone().into_bytes();
    bad[3] = if bad[3] == b'A' { b'B' } else { b'A' };
    assert_eq!(recovery::decode(core::str::from_utf8(&bad).unwrap()), None, "a typo is caught");
    let seed = recovery::seed(&code, recovery::argon2id).unwrap();
    h.put_slot(Slot::kem(SlotKind::Recovery, "recovery", &kem_public(&seed), [8u8; 32], &uuid, [4u8; 16], &dk).unwrap());
    let seed2 = recovery::seed(&recovery::decode(&text).unwrap(), recovery::argon2id).unwrap();
    assert_eq!(h.open_with_kem(SlotKind::Recovery, None, &seed2), Some(dk));
    // all of it survives encode / decode
    let back = Header::decode(&h.encode().unwrap()).unwrap();
    assert_eq!(back, h);
    assert_eq!(back.open_with_kem(SlotKind::Recovery, None, &seed2), Some(dk));
}

// ── the volume ───────────────────────────────────────────────────────────

const N: u64 = 65536;

fn plain_disk(seed: u64) -> (MemDev, Vec<u8>) {
    let lay = Layout::for_region(N).unwrap();
    let mut img = vec![0u8; N as usize * SECTOR];
    Rng(seed * 7 + 3).fill(&mut img[..lay.l as usize * SECTOR]);
    let model = img[..lay.l as usize * SECTOR].to_vec();
    (MemDev::from_image(img, seed), model)
}

fn new_header(dk: &[u8; 32]) -> Header {
    test_header(&Layout::for_region(N).unwrap(), dk)
}

fn reopen(img: Vec<u8>, dk: &[u8; 32], seed: u64) -> Option<Volume<MemDev>> {
    let mut dev = MemDev::from_image(img, seed);
    let f = read_header(&mut dev, N).unwrap()?;
    Some(Volume::open(dev, f.header, dk).expect("unlock + recovery"))
}

fn read_all<D: BlockDev>(v: &mut Volume<D>) -> Vec<u8> {
    let mut out = vec![0u8; v.logical() as usize * SECTOR];
    v.read(0, &mut out).expect("every sector authenticates");
    out
}

#[test]
fn encrypt_write_reopen_decrypt() {
    let dk = [0x77u8; 32];
    let (dev, mut model) = plain_disk(1);
    let mut v = Volume::create(dev, new_header(&dk), &dk).unwrap();
    // reads and writes work while the conversion is half way
    for _ in 0..10 {
        v.convert_step().unwrap();
    }
    let mut r = Rng(99);
    for _ in 0..50 {
        let lba = r.below(v.logical() - 64);
        let n = 1 + r.below(64) as usize;
        let mut b = vec![0u8; n * SECTOR];
        r.fill(&mut b);
        v.write(lba, &b).unwrap();
        model[lba as usize * SECTOR..(lba as usize + n) * SECTOR].copy_from_slice(&b);
    }
    while !v.convert_step().unwrap() {}
    v.finish_encrypt().unwrap();
    assert_eq!(read_all(&mut v), model);
    // the raw disk is not the plaintext anywhere
    let raw = v.dev.live_image();
    let same = (0..v.logical() as usize).filter(|&s| raw[s * SECTOR..(s + 1) * SECTOR] == model[s * SECTOR..(s + 1) * SECTOR]).count();
    assert_eq!(same, 0, "no sector stays readable");
    v.flush().unwrap();
    let img = v.dev.live_image();
    let mut v = reopen(img.clone(), &dk, 5).unwrap();
    assert_eq!(read_all(&mut v), model);
    // the wrong key is refused, not used
    let mut dev = MemDev::from_image(img, 1);
    let f = read_header(&mut dev, N).unwrap().unwrap();
    assert!(matches!(Volume::open(dev, f.header, &[0x78u8; 32]), Err(Error::WrongKey)));
    // and back to plaintext
    v.begin_decrypt().unwrap();
    while !v.convert_step().unwrap() {}
    v.finish_decrypt().unwrap();
    let raw = v.dev.live_image();
    assert_eq!(&raw[..model.len()], &model[..]);
    let mut d = MemDev::from_image(raw, 1);
    assert!(read_header(&mut d, N).unwrap().is_none(), "headers erased");
}

/// Power cuts at random points of an in-place encryption, then of a
/// decryption: every time the drive unlocks, resumes and ends up with every
/// byte the same.
#[test]
fn power_cut_during_conversion() {
    let dk = [0x31u8; 32];
    let (mut dev0, _) = plain_disk(0);
    // how many sector writes a whole encryption takes
    {
        let mut v = Volume::create(&mut dev0, new_header(&dk), &dk).unwrap();
        while !v.convert_step().unwrap() {}
        v.finish_encrypt().unwrap();
    }
    let total = dev0.writes;
    let mut r = Rng(1234);
    for round in 0..24u64 {
        let (mut dev, model) = plain_disk(round + 10);
        dev.cut_after = Some(if round < 3 { [0, 3, 40][round as usize] } else { r.below(total) });
        let res = (|| -> Result<(), Error> {
            let mut v = Volume::create(&mut dev, new_header(&dk), &dk)?;
            while !v.convert_step()? {}
            v.finish_encrypt()
        })();
        assert!(res.is_err(), "the cut happened");
        let img = dev.crash_image();
        // resume until it finishes -- a second cut during the resume too
        let mut img = img;
        let mut cuts = 0;
        loop {
            let mut d = MemDev::from_image(img.clone(), round);
            let Some(f) = read_header(&mut d, N).unwrap() else {
                // the cut came before the header: the disk is still plain
                assert_eq!(&img[..model.len()], &model[..], "round {round}: untouched");
                break;
            };
            if cuts == 0 && round % 3 == 0 {
                d.cut_after = Some(d.writes + r.below(20000));
            }
            let res = (|| -> Result<(), Error> {
                let mut v = Volume::open(&mut d, f.header, &dk)?;
                if v.hdr.state == State::Encrypting {
                    while !v.convert_step()? {}
                    v.finish_encrypt()?;
                }
                assert_eq!(read_all(&mut v), model, "round {round}: data intact");
                assert!(v.bad.is_empty());
                Ok(())
            })();
            match res {
                Ok(()) => break,
                Err(Error::Io(IoErr::PowerCut)) => {
                    cuts += 1;
                    img = d.crash_image();
                },
                Err(e) => panic!("round {round}: {e:?}"),
            }
        }
    }
    // decryption: cut, resume, plaintext identical
    for round in 0..12u64 {
        let (dev, model) = plain_disk(round + 50);
        let mut v = Volume::create(dev, new_header(&dk), &dk).unwrap();
        while !v.convert_step().unwrap() {}
        v.finish_encrypt().unwrap();
        v.flush().unwrap();
        let mut dev = MemDev::from_image(v.dev.live_image(), round);
        let start = dev.writes;
        dev.cut_after = Some(start + r.below(total));
        let f = read_header(&mut dev, N).unwrap().unwrap();
        let res = (|| -> Result<(), Error> {
            let mut v = Volume::open(&mut dev, f.header, &dk)?;
            v.begin_decrypt()?;
            while !v.convert_step()? {}
            v.finish_decrypt()
        })();
        let img = if res.is_err() { dev.crash_image() } else { dev.live_image() };
        let mut d = MemDev::from_image(img.clone(), round);
        match read_header(&mut d, N).unwrap() {
            None => assert_eq!(&img[..model.len()], &model[..], "decrypted fully"),
            Some(f) => {
                let mut v = Volume::open(&mut d, f.header, &dk).unwrap();
                assert_eq!(read_all(&mut v), model, "readable mid-decryption");
                match v.hdr.state {
                    State::Encrypted => v.begin_decrypt().unwrap(),
                    State::Decrypting | State::Plain => {},
                    s => panic!("{s:?}"),
                }
                while !v.convert_step().unwrap() {}
                v.finish_decrypt().unwrap();
                assert_eq!(&v.dev.live_image()[..model.len()], &model[..]);
            },
        }
    }
}

/// Power cuts in the middle of ordinary writes: afterwards every sector
/// authenticates and holds a version that was really written to it (writes
/// since the last flush may or may not have landed, as on any disk).
#[test]
fn power_cut_during_writes_torn_sectors() {
    let dk = [0x55u8; 32];
    let mut r = Rng(777);
    let mut repaired = 0;
    for round in 0..120u64 {
        let (dev, model) = plain_disk(round + 100);
        let mut v = Volume::create(dev, new_header(&dk), &dk).unwrap();
        while !v.convert_step().unwrap() {}
        v.finish_encrypt().unwrap();
        v.flush().unwrap();
        let l = v.logical() as usize;
        // history[s] = every version since the last completed flush
        let mut hist: Vec<Vec<Vec<u8>>> = (0..l).map(|s| vec![model[s * SECTOR..(s + 1) * SECTOR].to_vec()]).collect();
        let mut dev = MemDev::from_image(v.dev.live_image(), round);
        dev.cut_after = Some(dev.writes + 200 + r.below(6000));
        let f = read_header(&mut dev, N).unwrap().unwrap();
        let mut v = Volume::open(&mut dev, f.header, &dk).unwrap();
        loop {
            // hot spots: rewrite the same few sectors often
            let lba = if r.below(2) == 0 { r.below(64) } else { r.below(l as u64 - 300) } as usize;
            let n = 1 + r.below(if round % 2 == 0 { 300 } else { 12 }) as usize;
            let mut b = vec![0u8; n * SECTOR];
            r.fill(&mut b);
            for k in 0..n {
                hist[lba + k].push(b[k * SECTOR..(k + 1) * SECTOR].to_vec());
            }
            if v.write(lba as u64, &b).is_err() {
                break;
            }
            if r.below(8) == 0 {
                if v.flush().is_err() {
                    break;
                }
                for h in hist.iter_mut() {
                    let last = h.pop().unwrap();
                    h.clear();
                    h.push(last);
                }
            }
        }
        drop(v);
        let img = dev.crash_image();
        let mut v = reopen(img, &dk, round).unwrap();
        assert!(v.bad.is_empty(), "round {round}: recovery found bad sectors {:?}", v.bad);
        let data = read_all(&mut v);
        for s in 0..l {
            let got = &data[s * SECTOR..(s + 1) * SECTOR];
            assert!(hist[s].iter().any(|h| h == got), "round {round}: sector {s} holds a version never written");
        }
        repaired += v.stats.repaired;
    }
    std::println!("{repaired} tags repaired over 120 power cuts");
}

#[test]
fn tampering_is_reported_by_sector() {
    let dk = [0x66u8; 32];
    let (dev, model) = plain_disk(7);
    let mut v = Volume::create(dev, new_header(&dk), &dk).unwrap();
    while !v.convert_step().unwrap() {}
    v.finish_encrypt().unwrap();
    v.flush().unwrap();
    let lay = v.lay;
    let mut img = v.dev.live_image();
    img[1000 * SECTOR + 17] ^= 0x01; // a ciphertext byte
    let (ts, off) = lay.tag_pos(2000);
    img[ts as usize * SECTOR + off] ^= 0x80; // a tag byte
    // sectors 3000 and 3001 swapped, tags and all
    let (a, b) = (3000 * SECTOR, 3001 * SECTOR);
    let sa = img[a..a + SECTOR].to_vec();
    img.copy_within(b..b + SECTOR, a);
    img[b..b + SECTOR].copy_from_slice(&sa);
    let mut v = reopen(img, &dk, 1).unwrap();
    let mut one = [0u8; SECTOR];
    assert_eq!(v.read(1000, &mut one), Err(Error::Tamper(1000)));
    assert!(one.iter().all(|&x| x == 0) || one[..] != model[1000 * SECTOR..1001 * SECTOR]);
    assert_eq!(v.read(2000, &mut one), Err(Error::Tamper(2000)));
    assert_eq!(v.read(3000, &mut one), Err(Error::Tamper(3000)));
    v.read(999, &mut one).unwrap();
    assert_eq!(&one[..], &model[999 * SECTOR..1000 * SECTOR]);
    let bad = v.verify_all(|_, _| {}).unwrap();
    assert_eq!(bad, vec![1000, 2000, 3000, 3001]);
}

#[test]
fn conversion_stops_on_a_sector_it_does_not_recognise() {
    let dk = [0x21u8; 32];
    let (mut dev, _) = plain_disk(3);
    {
        let mut v = Volume::create(&mut dev, new_header(&dk), &dk).unwrap();
        for _ in 0..3 {
            v.convert_step().unwrap();
        }
        // cut inside chunk 3's ciphertext write: the chunk is half converted
        v.dev.cut_after = Some(v.dev.writes + 64 + 33 + 1000);
        assert!(v.convert_step().is_err());
    }
    let mut img = dev.crash_image();
    let victim = 3 * CHUNK + 2000; // not reached by the cut write: still plaintext
    img[victim as usize * SECTOR + 9] ^= 0x10;
    let mut d = MemDev::from_image(img.clone(), 1);
    let f = read_header(&mut d, N).unwrap().unwrap();
    match Volume::open(&mut d, f.header, &dk) {
        Err(Error::ConvertMismatch(s)) => assert_eq!(s, victim),
        other => panic!("expected a refusal, got {:?}", other.err()),
    }
    // and nothing past the victim was touched
    let after = d.live_image();
    assert_eq!(&after[(victim as usize) * SECTOR..(3 * CHUNK + CHUNK) as usize * SECTOR], &img[(victim as usize) * SECTOR..(3 * CHUNK + CHUNK) as usize * SECTOR]);
}

#[test]
fn patch_journal_redo() {
    let mut dev = MemDev::new(4096, 3);
    let writes: Vec<(u64, [u8; SECTOR])> = (0..3).map(|i| (10 + i * 100, [i as u8 + 1; SECTOR])).collect();
    dev.cut_after = Some(6); // record (4 sectors) + two of the three writes
    assert!(patch::apply(&mut dev, 2000, &writes).is_err());
    let mut d = MemDev::from_image(dev.crash_image(), 4);
    let mut buf = [0u8; SECTOR];
    // the record may not have landed at all (no flush yet)... force it durable in a second run
    if patch::recover(&mut d, 2000).unwrap() {
        for (lba, data) in &writes {
            d.read(*lba, &mut buf).unwrap();
            assert_eq!(&buf, data);
        }
    }
    let mut dev = MemDev::new(4096, 3);
    dev.cut_after = Some(4 + 2); // flushed record, then a cut mid-way
    let _ = patch::apply(&mut dev, 2000, &writes);
    dev.flush().ok();
    let mut d = MemDev::from_image(dev.crash_image(), 5);
    assert!(patch::recover(&mut d, 2000).unwrap(), "a whole record is redone");
    for (lba, data) in &writes {
        d.read(*lba, &mut buf).unwrap();
        assert_eq!(&buf, data);
    }
    assert!(!patch::recover(&mut d, 2000).unwrap(), "and erased afterwards");
}

#[test]
fn preauth_store_halves() {
    let lay = Layout::for_region(N).unwrap();
    let mut dev = MemDev::new(N, 9);
    let mut s = preauth::load(&mut dev, &lay).unwrap();
    assert!(s.files.is_empty());
    s.files.insert("users/live".into(), b"record".to_vec());
    s.files.insert("home/live/.keyring".into(), vec![7u8; 900]);
    preauth::save(&mut dev, &lay, &mut s).unwrap();
    s.files.insert("twofa/live".into(), b"on".to_vec());
    dev.cut_after = Some(dev.writes + 1); // a torn second save
    assert!(preauth::save(&mut dev, &lay, &mut s.clone()).is_err());
    let mut d = MemDev::from_image(dev.crash_image(), 2);
    let back = preauth::load(&mut d, &lay).unwrap();
    assert_eq!(back.gen, 1);
    assert_eq!(back.files.len(), 2);
}

/// Throughput on this machine (`cargo test --release -- --ignored --nocapture throughput`).
#[test]
#[ignore]
fn throughput() {
    use std::time::Instant;
    let s = siv::Siv::new(&[1u8; 32]);
    let mut buf = vec![0u8; 512];
    let n = 200_000;
    let t = Instant::now();
    for i in 0..n {
        let mut nonce = [0u8; 12];
        nonce[..8].copy_from_slice(&(i as u64).to_le_bytes());
        let _ = s.seal(&nonce, b"aad-24-bytes-like-a-sect", &mut buf);
    }
    let mbs = (n * 512) as f64 / t.elapsed().as_secs_f64() / 1e6;
    std::println!("AES-256-GCM-SIV, 512-byte sectors: {mbs:.0} MB/s per core (AES-NI: {})", std::is_x86_feature_detected!("aes"));
    let dk = [9u8; 32];
    let (dev, _) = plain_disk(1);
    let mut v = Volume::create(dev, new_header(&dk), &dk).unwrap();
    let t = Instant::now();
    while !v.convert_step().unwrap() {}
    let conv = v.logical() as f64 * 512.0 / t.elapsed().as_secs_f64() / 1e6;
    v.finish_encrypt().unwrap();
    let mut b = vec![0u8; 256 * 512];
    let t = Instant::now();
    let mut lba = 0;
    while lba + 256 <= v.logical() {
        v.read(lba, &mut b).unwrap();
        lba += 256;
    }
    let rd = lba as f64 * 512.0 / t.elapsed().as_secs_f64() / 1e6;
    let t = Instant::now();
    let mut lba = 0;
    while lba + 256 <= v.logical() {
        v.write(lba, &b).unwrap();
        lba += 256;
    }
    let wr = lba as f64 * 512.0 / t.elapsed().as_secs_f64() / 1e6;
    std::println!("volume on a RAM disk: in-place conversion {conv:.0} MB/s, read {rd:.0} MB/s, write {wr:.0} MB/s (128 KiB requests; journal + tags included)");
}
