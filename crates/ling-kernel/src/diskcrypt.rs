//! Drive encryption, kernel side: the system drive (lingfs) and the data
//! drives (FAT32 / exFAT: media/data, media/disk1 ...) sealed sector by
//! sector, unlocked by the normal sign-in. The format and every crash rule
//! live in `ling-diskcrypt` (host-tested); this file finds the drives, hands
//! their sectors to it, and ties it to sign-in. Design + threat model:
//! LingOS docs/disk-encryption.md.
//!
//! * Each drive has its own random 256-bit key (DK). Its header holds DK
//!   wrapped for every account (a key from that account's keyring master,
//!   which opens with the sign-in password through Argon2id), for the
//!   recovery code (ML-KEM-1024), and for accounts an admin granted (ML-KEM
//!   to the account's keyring public key).
//! * Before anyone signs in, lingfs runs on a RAM volume seeded from the
//!   plaintext pre-auth store (accounts, keyrings, 2FA / security-key state,
//!   SSH host key, locale, network): sign-in and SSH work, nothing else of
//!   the drive is readable. The first sign-in (desktop or SSH) unlocks the
//!   drives, swaps lingfs onto the real volume and starts the boot services
//!   that were waiting.
//! * Changes made to the pre-auth files while locked are checked against
//!   the real (encrypted) copies at unlock: only the unlocking account's own
//!   files may change; anything else is put back.

use crate::fs::disks::DiskId;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use ling_diskcrypt::header::{self, Header, Slot, SlotKind, State};
use ling_diskcrypt::layout::Layout;
use ling_diskcrypt::volume::{Mode, Volume};
use ling_diskcrypt::{patch, preauth, recovery, BlockDev, Error, IoErr};

/// The system drive's encrypted region: the first 64 MiB of the LingOS
/// partition (lingfs's two slots are ~32.4 MiB; the rest of the partition
/// stays unused, as before).
pub const SYS_REGION: u64 = 131072;

// ── block devices ────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Backing {
    /// A SATA / NVMe disk (absolute sectors).
    Disk(DiskId),
    /// The second IDE disk (QEMU tests' media/disk1).
    AtaSlave,
    /// The primary SATA / IDE disk the old raw layout uses.
    RawPrimary,
}

#[derive(Clone, Copy)]
pub struct KDev {
    b: Backing,
    first: u64,
    n: u64,
}

impl BlockDev for KDev {
    fn sectors(&self) -> u64 {
        self.n
    }
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), IoErr> {
        let cnt = (buf.len() / 512) as u64;
        if lba + cnt > self.n {
            return Err(IoErr::Range);
        }
        let at = self.first + lba;
        let r = match self.b {
            Backing::Disk(id) => crate::fs::disks::read(id, at, buf),
            Backing::AtaSlave => crate::drivers::ata::read_slave(at as u32, buf),
            Backing::RawPrimary => (|| {
                for (k, s) in buf.chunks_mut(512).enumerate() {
                    let mut sec = [0u8; 512];
                    crate::fs::blockdev::raw_read((at + k as u64) as u32, &mut sec)?;
                    s.copy_from_slice(&sec);
                }
                Ok(())
            })(),
        };
        r.map_err(|_| IoErr::Io)
    }
    fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), IoErr> {
        let cnt = (buf.len() / 512) as u64;
        if lba + cnt > self.n {
            return Err(IoErr::Range);
        }
        let at = self.first + lba;
        let r = match self.b {
            Backing::Disk(id) => crate::fs::disks::write(id, at, buf),
            Backing::AtaSlave => crate::drivers::ata::write_slave(at as u32, buf),
            Backing::RawPrimary => (|| {
                for (k, s) in buf.chunks(512).enumerate() {
                    crate::fs::blockdev::raw_write((at + k as u64) as u32, s.try_into().unwrap())?;
                }
                Ok(())
            })(),
        };
        r.map_err(|_| IoErr::Io)
    }
    fn flush(&mut self) -> Result<(), IoErr> {
        match self.b {
            Backing::Disk(id) => crate::fs::disks::flush(id).map_err(|_| IoErr::Io),
            // the ATA driver waits for each write to reach the medium
            _ => Ok(()),
        }
    }
}

// ── the drives ───────────────────────────────────────────────────────────

#[derive(Clone, PartialEq)]
enum Task {
    Idle,
    Converting,
    Failed(String),
}

pub struct Drive {
    /// "system", "data", "disk1", "lingdata" ...
    pub name: String,
    /// media/<name> for a data drive.
    media: Option<String>,
    dev: KDev,
    hdr: Option<Header>,
    vol: Option<Volume<KDev>>,
    system: bool,
    busy: bool,
    task: Task,
    /// Sectors already reported (so a scan does not flood the log).
    told: alloc::collections::BTreeSet<u64>,
    /// Throughput of the last conversion run (bytes, microseconds).
    conv_stats: (u64, u64),
}

static mut DRIVES: Vec<Drive> = Vec::new();
/// The system drive: 0 = not encrypted, 1 = locked (lingfs on RAM), 2 = unlocked.
static mut SYS: u8 = 0;
/// The pre-auth store (system drive), kept in memory.
static mut STORE: Option<preauth::Store> = None;
/// Writes made while loading the store into the RAM lingfs are not mirrored back.
static mut SUPPRESS: bool = false;
/// `crypt encrypt` waiting for `crypt confirm` (drive, the code shown).
static mut PENDING: Option<(String, [u8; 32])> = None;
static mut MESSENGER_WAITING: bool = false;
/// The locked boot's RAM volume holds the pre-auth files (until then a commit
/// on the still empty RAM volume must not be mistaken for "everything deleted").
static mut RAM_SEEDED: bool = false;

fn drives() -> &'static mut Vec<Drive> {
    unsafe { &mut *(&raw mut DRIVES) }
}

fn find(name: &str) -> Option<usize> {
    drives().iter().position(|d| d.name == name)
}

fn log(s: &str) {
    crate::console_write(s.as_bytes());
}

/// Run `f` on drive `i`'s volume, one task at a time (a driver may yield
/// mid-I/O; another task's sector call waits for it).
fn with_vol<R>(i: usize, f: impl FnOnce(&mut Volume<KDev>) -> R) -> Option<R> {
    loop {
        if !drives()[i].busy {
            break;
        }
        crate::proc::sched::yield_now();
        crate::coro::yield_now();
    }
    drives()[i].busy = true;
    let r = drives()[i].vol.as_mut().map(f);
    drives()[i].busy = false;
    r
}

fn add_drive(name: &str, media: Option<&str>, dev: KDev, hdr: Option<Header>, system: bool) -> usize {
    if let Some(i) = find(name) {
        drives().remove(i);
    }
    drives().push(Drive {
        name: String::from(name),
        media: media.map(String::from),
        dev,
        hdr,
        vol: None,
        system,
        busy: false,
        task: Task::Idle,
        told: Default::default(),
        conv_stats: (0, 0),
    });
    drives().len() - 1
}

fn report_bad(i: usize, bad: &[u64]) {
    for &s in bad {
        if drives()[i].told.insert(s) {
            log(&format!(
                "crypt: sector {s} of the {} drive failed its integrity check (tampered with or damaged) -- its data is not returned; `crypt verify {}` lists the files\n",
                drives()[i].name, drives()[i].name
            ));
        }
    }
}

// ── the system drive (lingfs) ────────────────────────────────────────────

/// blockdev found lingfs's place: is it an encrypted region?
pub fn probe_system(b: Backing, first: u64, count: u64) {
    let n = SYS_REGION.min(count);
    if Layout::for_region(n).is_none() {
        return;
    }
    let mut dev = KDev { b, first, n };
    let hdr = match header::read_header(&mut dev, n) {
        Ok(Some(f)) if f.header.state != State::Plain => Some(f.header),
        _ => None,
    };
    let enc = hdr.is_some();
    add_drive("system", None, dev, hdr, true);
    if enc {
        unsafe { SYS = 1 };
        log("storage: the system drive is encrypted -- locked until someone signs in (sign-in data comes from the pre-sign-in store)\n");
        load_store();
    }
}

/// The old raw layout (lingfs on the whole primary disk): does an encrypted
/// region start at lingfs's base? (blockdev's "is this disk ours" check.)
pub fn raw_is_encrypted() -> bool {
    let mut dev = KDev { b: Backing::RawPrimary, first: crate::fs::lingfs::LINGFS_BASE_LBA as u64, n: SYS_REGION };
    matches!(header::read_header(&mut dev, SYS_REGION), Ok(Some(_)))
}

/// 0 = plain, 1 = locked, 2 = unlocked (blockdev routes lingfs sectors by it).
pub fn sys_route() -> u8 {
    unsafe { SYS }
}

pub fn sys_locked() -> bool {
    unsafe { SYS == 1 }
}

/// Boot services, the scheduler and startup programs wait while any
/// encrypted drive is still locked (their files are not there yet).
pub fn services_must_wait() -> bool {
    drives().iter().any(|d| d.hdr.is_some() && d.vol.is_none())
}

/// lingfs sector `rel` (from the start of the region) through the volume.
pub fn sys_read(rel: u64, buf: &mut [u8; 512]) -> Result<(), ()> {
    let Some(i) = find("system") else { return Err(()) };
    match with_vol(i, |v| v.read(rel, buf)) {
        Some(Ok(())) => Ok(()),
        Some(Err(Error::Tamper(s))) => {
            report_bad(i, &[s]);
            Err(())
        },
        _ => Err(()),
    }
}

pub fn sys_write(rel: u64, buf: &[u8; 512]) -> Result<(), ()> {
    let Some(i) = find("system") else { return Err(()) };
    match with_vol(i, |v| v.write(rel, buf)) {
        Some(Ok(())) => Ok(()),
        _ => Err(()),
    }
}

/// After lingfs mounted (on the RAM volume while locked): fill it with the
/// pre-auth files so sign-in, SSH and the sign-in screen work.
pub fn after_boot_mount() {
    if !sys_locked() {
        return;
    }
    let files = store().files.clone();
    unsafe { SUPPRESS = true };
    for (p, d) in &files {
        let _ = crate::fs::lingfs::write_path_any(p, d);
    }
    unsafe {
        SUPPRESS = false;
        RAM_SEEDED = true;
    }
    log(&format!("crypt: {} sign-in files loaded from the pre-sign-in store\n", files.len()));
}

fn store() -> &'static mut preauth::Store {
    unsafe {
        let s = &mut *(&raw mut STORE);
        if s.is_none() {
            *s = Some(preauth::Store::default());
        }
        s.as_mut().unwrap()
    }
}

fn load_store() {
    let Some(i) = find("system") else { return };
    let mut dev = drives()[i].dev;
    let Some(lay) = Layout::for_region(dev.n) else { return };
    if let Ok(s) = preauth::load(&mut dev, &lay) {
        unsafe { *(&raw mut STORE) = Some(s) };
    }
}

fn save_store() -> bool {
    let Some(i) = find("system") else { return false };
    let Some(lay) = Layout::for_region(drives()[i].dev.n) else { return false };
    let s = store();
    let r = if drives()[i].vol.is_some() {
        with_vol(i, |v| preauth::save(&mut v.dev, &lay, s)).unwrap_or(Err(Error::Range))
    } else {
        let mut dev = drives()[i].dev;
        preauth::save(&mut dev, &lay, s)
    };
    if r.is_err() {
        log("crypt: could not write the pre-sign-in store\n");
    }
    r.is_ok()
}

/// Is this lingfs path one sign-in needs before the drive is unlocked?
pub fn is_preauth(p: &str) -> bool {
    let p = p.trim_start_matches('/');
    const DIRS: [&str; 5] = ["users/", "twofa/", "seckey/", "sshkeys/", "diskcrypt/"];
    if DIRS.iter().any(|d| p.starts_with(d)) || PRE_FILES.contains(&p) {
        return true;
    }
    // home/<user>/.keyring
    if let Some(rest) = p.strip_prefix("home/") {
        if let Some((u, f)) = rest.split_once('/') {
            return !u.is_empty() && f == ".keyring";
        }
    }
    false
}

/// Single files sign-in, the sign-in screen or SSH read before unlocking.
const PRE_FILES: [&str; 16] = [
    "password_reset", "locale", "hostname", "netstatic", "dns", "ssh_host_seed", "services", "startup", "display_mode", "termtheme", "wallpaper",
    "setup.conf", "settings", "audiodev", "kbdlayout", "motd",
];

fn read_lingfs(p: &str) -> Option<Vec<u8>> {
    let n = crate::fs::lingfs::file_size(p)?;
    let mut buf = vec![0u8; n.max(1)];
    match crate::fs::lingfs::read_file_all(p, &mut buf) {
        Ok(Some(k)) => {
            buf.truncate(k);
            Some(buf)
        },
        _ => None,
    }
}

fn list_files(dir: &str) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let mut nb = [0u8; 64];
    let mut i = 0;
    while let Some((len, is_dir)) = crate::fs::lingfs::list_entry(dir, i, &mut nb) {
        out.push((String::from_utf8_lossy(&nb[..len.min(64)]).into_owned(), is_dir));
        i += 1;
    }
    out
}

/// Every pre-auth file in lingfs right now.
fn collect_preauth() -> BTreeMap<String, Vec<u8>> {
    let mut m = BTreeMap::new();
    for dir in ["users", "twofa", "seckey", "sshkeys", "diskcrypt", "diskcrypt/kem"] {
        for (name, is_dir) in list_files(dir) {
            if !is_dir {
                let p = format!("{dir}/{name}");
                if let Some(d) = read_lingfs(&p) {
                    m.insert(p, d);
                }
            }
        }
    }
    for f in PRE_FILES {
        if let Some(d) = read_lingfs(f) {
            m.insert(String::from(f), d);
        }
    }
    for (u, is_dir) in list_files("home") {
        if is_dir {
            let p = format!("home/{u}/.keyring");
            if let Some(d) = read_lingfs(&p) {
                m.insert(p, d);
            }
        }
    }
    m
}

/// What the pre-auth part of lingfs looks like: content hashes of its
/// folders and files (lingfs is content-addressed, so any change shows).
fn preauth_fingerprint() -> Vec<Option<crate::fs::lingfs::Hash>> {
    use crate::fs::lingfs::entry_hash;
    let mut v: Vec<Option<crate::fs::lingfs::Hash>> = ["users", "twofa", "seckey", "sshkeys", "diskcrypt"].iter().map(|p| entry_hash(p)).collect();
    v.extend(PRE_FILES.iter().map(|p| entry_hash(p)));
    for (u, is_dir) in list_files("home") {
        if is_dir {
            v.push(entry_hash(&format!("home/{u}/.keyring")));
        }
    }
    v
}

static mut LAST_FP: Vec<Option<crate::fs::lingfs::Hash>> = Vec::new();

/// After every lingfs commit: keep the pre-auth store in step with lingfs
/// (account created, password changed, 2FA turned on, keyring made ...).
pub fn after_commit() {
    if unsafe { SYS == 0 || SUPPRESS || (SYS == 1 && !RAM_SEEDED) } {
        return;
    }
    let fp = preauth_fingerprint();
    let last = unsafe { &mut *(&raw mut LAST_FP) };
    if *last == fp {
        return;
    }
    *last = fp;
    let mut all = collect_preauth();
    let s = store();
    if unsafe { SYS == 1 } {
        // locked: files can be added or changed (a keyring made, 2FA state), never
        // dropped -- a missing file here means a read failed, not a deletion
        for (p, d) in &s.files {
            all.entry(p.clone()).or_insert_with(|| d.clone());
        }
    }
    if all.is_empty() && !s.files.is_empty() {
        log("crypt: the pre-sign-in files read back empty -- the store is left as it is\n");
        return;
    }
    if all != s.files {
        s.files = all;
        save_store();
    }
}

/// The files `who` may change before unlocking (its own sign-in state).
fn owned_by(p: &str, who: Option<&str>) -> bool {
    let Some(u) = who else { return false };
    [format!("users/{u}"), format!("twofa/{u}"), format!("seckey/{u}"), format!("sshkeys/{u}"), format!("home/{u}/.keyring"), format!("diskcrypt/kem/{u}")]
        .iter()
        .any(|x| x == p)
}

/// The system drive just unlocked: lingfs moves from the RAM volume to the
/// real one, and the pre-auth store is checked against it.
fn swap_system(i: usize, who: Option<&str>) -> Result<(), String> {
    use crate::fs::lingfs;
    let _g = lingfs::FsGuard::new();
    // whatever happened on the RAM volume while locked, by path
    let before = collect_preauth();
    unsafe { SYS = 2 };
    if !lingfs::commit::select_slot() {
        unsafe { SYS = 1 };
        lingfs::commit::select_slot();
        let _ = lingfs::mount();
        return Err(String::from("the unlocked system drive holds no lingfs volume -- staying on the RAM volume (nothing was changed)"));
    }
    if lingfs::mount().is_err() {
        unsafe { SYS = 1 };
        lingfs::commit::select_slot();
        let _ = lingfs::mount();
        return Err(String::from("the system drive's lingfs could not be read -- staying on the RAM volume"));
    }
    let _ = lingfs::seed_defaults();
    // reconcile: the encrypted copy is trusted; the unlocking account's own
    // sign-in files may have changed while locked (2FA counters, a new keyring ...)
    let trusted = collect_preauth();
    let mut s = trusted.clone();
    let mut rejected = Vec::new();
    unsafe { SUPPRESS = true };
    for (p, d) in &before {
        if trusted.get(p) == Some(d) {
            continue;
        }
        if owned_by(p, who) {
            if lingfs::write_path_any(p, d).is_ok() {
                s.insert(p.clone(), d.clone());
            }
        } else {
            rejected.push(p.clone());
        }
    }
    unsafe { SUPPRESS = false };
    for p in &rejected {
        log(&format!("crypt: a change to {p} made before sign-in was not kept (only the signing-in account's own files may change)\n"));
    }
    let st = store();
    if st.files != s {
        st.files = s;
        save_store();
    }
    let _ = i;
    let u = lingfs::current_user();
    if !u.is_empty() && u != "root" {
        crate::fs::users::ensure_home(u);
    }
    Ok(())
}

// ── data drives (media) ──────────────────────────────────────────────────

/// media found a data volume: is it encrypted? True = do not mount it plain
/// (it is mounted through the volume once unlocked). Also finishes a
/// boot-region patch or a decryption a power cut interrupted.
pub fn claim_media(b: Backing, first: u64, count: u64, drive: &str, media: &str) -> bool {
    if let Some(i) = find(drive) {
        if drives()[i].hdr.is_some() {
            return true; // known and encrypted (mounted through its volume when unlocked)
        }
    }
    let n = count;
    let Some(lay) = Layout::for_region(n) else { return false };
    let mut dev = KDev { b, first, n };
    if let Ok(true) = patch::recover(&mut dev, lay.aux) {
        log(&format!("crypt: finished the {drive} drive's interrupted boot-region update\n"));
    }
    match header::read_header(&mut dev, n) {
        Ok(Some(f)) if f.header.state == State::Plain => {
            // decryption had finished: the tombstone only needs erasing
            let _ = header::erase_headers(&mut dev, &lay);
            add_drive(drive, Some(media), dev, None, false);
            false
        },
        Ok(Some(f)) => {
            add_drive(drive, Some(media), dev, Some(f.header), false);
            log(&format!("storage: the {drive} drive is encrypted -- media/{media} appears after sign-in\n"));
            true
        },
        _ => {
            add_drive(drive, Some(media), dev, None, false);
            false
        },
    }
}

/// media's sector calls for `Device::Crypt(i)` (region-relative sectors).
pub fn media_read(i: u8, lba: u32, buf: &mut [u8]) -> Result<(), ()> {
    let i = i as usize;
    match with_vol(i, |v| v.read(lba as u64, buf)) {
        Some(Ok(())) => Ok(()),
        Some(Err(Error::Tamper(s))) => {
            report_bad(i, &[s]);
            Err(())
        },
        _ => Err(()),
    }
}

pub fn media_write(i: u8, lba: u32, buf: &[u8]) -> Result<(), ()> {
    match with_vol(i as usize, |v| v.write(lba as u64, buf)) {
        Some(Ok(())) => Ok(()),
        _ => Err(()),
    }
}

pub fn media_flush(i: u8) -> bool {
    matches!(with_vol(i as usize, |v| v.flush()), Some(Ok(())))
}

fn mount_media(i: usize) {
    let Some(m) = drives()[i].media.clone() else { return };
    crate::fs::media::unmount_name(&m);
    if crate::fs::media::mount_part_keep(crate::fs::media::Device::Crypt(i as u8), &m, 0).is_err() {
        log(&format!("crypt: the {} drive unlocked but holds no FAT / exFAT volume\n", drives()[i].name));
    } else {
        log(&format!("crypt: media/{m} mounted (encrypted)\n"));
    }
}

// ── unlocking ────────────────────────────────────────────────────────────

fn unlock_drive(i: usize, dk: [u8; 32], who: Option<&str>) -> Result<(), String> {
    let Some(hdr) = drives()[i].hdr.clone() else { return Err(String::from("not encrypted")) };
    if drives()[i].vol.is_some() {
        return Ok(());
    }
    let t0 = crate::arch::timer::now_us();
    let uuid = hdr.uuid;
    let v = Volume::open(drives()[i].dev, hdr, &dk).map_err(|e| format!("{e:?}"))?;
    remember_dk(uuid, dk);
    let bad: Vec<u64> = v.bad.iter().copied().collect();
    let repaired = v.stats.repaired;
    let converting = v.mode != Mode::Cipher;
    drives()[i].vol = Some(v);
    log(&format!(
        "crypt: the {} drive unlocked{} in {} ms{}\n",
        drives()[i].name,
        who.map(|w| format!(" for {w}")).unwrap_or_default(),
        crate::arch::timer::now_us().saturating_sub(t0) / 1000,
        if repaired > 0 { format!(" ({repaired} tags repaired after a power cut)") } else { String::new() }
    ));
    report_bad(i, &bad);
    if drives()[i].system {
        if let Err(e) = swap_system(i, who) {
            log(&format!("crypt: {e}\n"));
        }
    } else {
        mount_media(i);
    }
    if converting {
        drives()[i].task = Task::Converting;
        log(&format!("crypt: resuming the {} drive's conversion\n", drives()[i].name));
    }
    if !services_must_wait() && unsafe { MESSENGER_WAITING } {
        unsafe { MESSENGER_WAITING = false };
        crate::drivers::messenger::start();
    }
    Ok(())
}

/// Messenger asks whether it may start (its files are on the system drive).
pub fn messenger_may_start() -> bool {
    if sys_locked() {
        unsafe { MESSENGER_WAITING = true };
        return false;
    }
    true
}

fn user_ek_path(user: &str) -> String {
    format!("diskcrypt/kem/{user}")
}

fn rand32() -> [u8; 32] {
    let mut b = [0u8; 32];
    if !crate::crypto::random_bytes(&mut b) {
        // no hardware RNG: never encrypt with a guessable key
        panic!("diskcrypt: no hardware random source");
    }
    b
}

fn rand16() -> [u8; 16] {
    let r = rand32();
    r[..16].try_into().unwrap()
}

/// A keyring opened (desktop sign-in, or SSH with the password): unlock the
/// drives this account has a slot on, and give it a slot on every unlocked
/// drive it lacks one for.
pub fn on_sign_in(user: &str, master: &[u8; 32]) {
    if drives().iter().all(|d| d.hdr.is_none()) {
        // nothing encrypted: just keep the account's public key current
        publish_ek(user, master);
        return;
    }
    let seed = header::user_kem_seed(master);
    let mut order: Vec<usize> = (0..drives().len()).collect();
    order.sort_by_key(|&i| !drives()[i].system); // the system drive first
    for i in order {
        let Some(h) = drives()[i].hdr.clone() else { continue };
        if drives()[i].vol.is_some() {
            continue;
        }
        let dk = h.open_with_master(user, master).or_else(|| h.open_with_kem(SlotKind::Kem, Some(user), &seed));
        match dk {
            Some(dk) => {
                if let Err(e) = unlock_drive(i, dk, Some(user)) {
                    log(&format!("crypt: the {} drive did not unlock: {e}\n", drives()[i].name));
                }
            },
            None => log(&format!("crypt: {user} has no key slot on the {} drive (it stays locked)\n", drives()[i].name)),
        }
    }
    publish_ek(user, master);
    ensure_user_slots(user, master);
}

/// Every unlocked drive gets a working User slot for `user`.
fn ensure_user_slots(user: &str, master: &[u8; 32]) {
    for i in 0..drives().len() {
        if drives()[i].vol.is_none() {
            continue;
        }
        let ok = with_vol(i, |v| {
            if v.hdr.open_with_master(user, master).is_some() {
                return Ok(false);
            }
            let dk = dk_of(v);
            let uuid = v.hdr.uuid;
            v.hdr.slots.retain(|s| !(s.name == user && s.kind != SlotKind::Recovery));
            v.hdr.put_slot(Slot::user(user, master, &uuid, rand16(), &dk));
            v.commit_header().map(|_| true)
        });
        match ok {
            Some(Ok(true)) => {
                drives()[i].hdr = drives()[i].vol.as_ref().map(|v| v.hdr.clone());
                log(&format!("crypt: {user} can now unlock the {} drive\n", drives()[i].name));
            },
            Some(Err(e)) => log(&format!("crypt: could not add {user}'s key slot: {e:?}\n")),
            _ => {},
        }
    }
}

/// The open drive key of a volume (kept for re-wrapping new slots).
fn dk_of(v: &Volume<KDev>) -> [u8; 32] {
    unsafe { (*(&raw const DKS)).get(&v.hdr.uuid).copied().unwrap_or([0; 32]) }
}

/// Drive keys of the unlocked drives, by volume id (RAM only).
static mut DKS: BTreeMap<[u8; 16], [u8; 32]> = BTreeMap::new();

fn remember_dk(uuid: [u8; 16], dk: [u8; 32]) {
    unsafe { (*(&raw mut DKS)).insert(uuid, dk) };
}

/// Publish the account's ML-KEM-1024 public key (admins wrap drive keys to it).
fn publish_ek(user: &str, master: &[u8; 32]) {
    let ek = header::kem_public(&header::user_kem_seed(master));
    let p = user_ek_path(user);
    if read_lingfs(&p).as_deref() != Some(&ek[..]) {
        let _ = crate::fs::lingfs::write_path_any(&p, &ek);
    }
}

/// SSH sign-in with a password: open the keyring without starting a desktop
/// session and unlock the drives.
pub fn unlock_with_password(user: &str, secret: &str) {
    if drives().iter().all(|d| d.hdr.is_none() || d.vol.is_some()) {
        return;
    }
    let mut tries = Vec::new();
    let n = secret.len();
    if crate::fs::twofa::enabled(user) && n > 6 && secret.is_char_boundary(n - 6) {
        tries.push(&secret[..n - 6]);
    }
    tries.push(secret);
    for pw in tries {
        // only the real password (never "password + code" read as one): a keyring
        // made here is sealed with what is tried
        if tries_len_gt1(n, user) && !crate::fs::users::verify(user, pw) {
            continue;
        }
        if let Some(m) = crate::keyring::master_for(user, pw) {
            on_sign_in(user, &m);
            return;
        }
    }
    log(&format!("crypt: {user} signed in over SSH but the keyring did not open -- drives stay locked\n"));
}

fn tries_len_gt1(n: usize, user: &str) -> bool {
    crate::fs::twofa::enabled(user) && n > 6
}

/// An admin made (or remade) an account: give it a keyring now, and a slot
/// on every unlocked drive, so it can unlock them at its first sign-in.
pub fn on_user_created(user: &str, password: &str) {
    if drives().iter().all(|d| d.vol.is_none()) {
        return;
    }
    if let Some(m) = crate::keyring::master_for(user, password) {
        publish_ek(user, &m);
        ensure_user_slots(user, &m);
    }
}

// ── conversion (driven from the desktop's frame loop) ────────────────────

/// From every present(): convert chunks for up to ~6 ms per frame.
pub fn tick() {
    for i in 0..drives().len() {
        if drives()[i].task != Task::Converting || drives()[i].busy {
            continue;
        }
        let t0 = crate::arch::timer::now_us();
        let mut chunks = 0u64;
        loop {
            let Some(r) = with_vol(i, |v| v.convert_step()) else { break };
            match r {
                Ok(false) => chunks += 1,
                Ok(true) => {
                    finish(i);
                    break;
                },
                Err(e) => {
                    let msg = match e {
                        Error::Tamper(s) | Error::ConvertMismatch(s) => {
                            format!("sector {s} is neither the expected plaintext nor valid ciphertext -- stopped, nothing more written (`crypt resume` retries)")
                        },
                        e => format!("{e:?}"),
                    };
                    log(&format!("crypt: the {} drive's conversion stopped: {msg}
", drives()[i].name));
                    drives()[i].task = Task::Failed(msg);
                    break;
                },
            }
            if crate::arch::timer::now_us().saturating_sub(t0) > 6000 {
                break;
            }
        }
        let s = &mut drives()[i].conv_stats;
        s.0 += chunks << 20;
        s.1 += crate::arch::timer::now_us().saturating_sub(t0);
    }
}

fn finish(i: usize) {
    let enc = matches!(drives()[i].vol.as_ref().map(|v| v.mode), Some(Mode::Encrypting(_)));
    if enc {
        match with_vol(i, |v| v.finish_encrypt()) {
            Some(Ok(())) => {
                drives()[i].hdr = drives()[i].vol.as_ref().map(|v| v.hdr.clone());
                drives()[i].task = Task::Idle;
                log(&format!("crypt: the {} drive is fully encrypted\n", drives()[i].name));
            },
            r => {
                let msg = format!("{:?}", r.map(|x| x.err()));
                drives()[i].task = Task::Failed(msg);
            },
        }
        return;
    }
    // decrypted: give a shrunk filesystem its space back, then retire the header
    if let Some(m) = drives()[i].media.clone() {
        let _ = crate::fs::media::flush(&format!("media/{m}"));
        crate::fs::media::unmount_name(&m);
    }
    let info = drives()[i].vol.as_ref().map(|v| v.hdr.fs_info).unwrap_or([0; 64]);
    let r = with_vol(i, |v| -> Result<(), Error> {
        if info[0] != 0 {
            let lay = v.lay;
            let w = fs_restore(&mut v.dev, &info)?;
            patch::apply(&mut v.dev, lay.aux, &w)?;
        }
        v.finish_decrypt()
    });
    match r {
        Some(Ok(())) => {
            let d = &mut drives()[i];
            d.vol = None;
            d.hdr = None;
            d.task = Task::Idle;
            if d.system {
                unsafe { SYS = 0 };
            }
            log(&format!("crypt: the {} drive is plain again\n", d.name));
            if let Some(m) = d.media.clone() {
                let dev = d.dev;
                let media_dev = match dev.b {
                    Backing::Disk(id) => crate::fs::media::Device::Disk(id),
                    _ => crate::fs::media::Device::AtaSlave,
                };
                let _ = crate::fs::media::mount_part_keep(media_dev, &m, dev.first as u32);
            }
        },
        r => {
            let msg = format!("{:?}", r.map(|x| x.err()));
            log(&format!("crypt: finishing the decryption failed: {msg}\n"));
            drives()[i].task = Task::Failed(msg);
        },
    }
}

// ── filesystems: fit, shrink, restore ────────────────────────────────────

fn le16(b: &[u8], o: usize) -> u32 {
    u16::from_le_bytes([b[o], b[o + 1]]) as u32
}
fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn le64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

enum Fit {
    /// The filesystem already ends before L.
    Fits(&'static str),
    /// It must shrink by this much; the patch writes and the old geometry.
    Shrink(&'static str, Vec<(u64, [u8; 512])>, [u8; 64], u64),
}

fn exfat_checksum(sectors: &[u8]) -> u32 {
    let mut sum: u32 = 0;
    for (i, &b) in sectors.iter().enumerate() {
        if i == 106 || i == 107 || i == 112 {
            continue;
        }
        sum = sum.rotate_right(1).wrapping_add(b as u32);
    }
    sum
}

fn exfat_region(boot: &[u8]) -> Vec<(u64, [u8; 512])> {
    // boot = sectors 0..=10; sector 11 = checksum; backup copy at 12..=23
    let sum = exfat_checksum(boot);
    let mut cs = [0u8; 512];
    for k in 0..128 {
        cs[k * 4..k * 4 + 4].copy_from_slice(&sum.to_le_bytes());
    }
    let mut w = Vec::new();
    for base in [0u64, 12] {
        for s in 0..11 {
            w.push((base + s, boot[s as usize * 512..(s as usize + 1) * 512].try_into().unwrap()));
        }
        w.push((base + 11, cs));
    }
    w
}

/// Whether the volume at the region's start fits in `l` sectors, and how to
/// shrink it if not (only when every cluster past the new end is free).
fn fs_fit(dev: &mut KDev, l: u64) -> Result<Fit, String> {
    let mut bs = [0u8; 512];
    dev.read(0, &mut bs).map_err(|_| String::from("cannot read the boot sector"))?;
    if &bs[3..11] == b"EXFAT   " {
        if bs[108] != 9 {
            return Err(String::from("exFAT with sectors other than 512 bytes is not supported yet"));
        }
        let spcs = bs[109] as u32;
        let vol_len = le64(&bs, 72);
        let fat_off = le32(&bs, 80) as u64;
        let heap = le32(&bs, 88) as u64;
        let cc = le32(&bs, 92);
        let root = le32(&bs, 96);
        if vol_len <= l {
            return Ok(Fit::Fits("exFAT"));
        }
        let new_cc = ((l - heap) >> spcs) as u32;
        if new_cc == 0 || new_cc >= cc {
            return Err(String::from("the exFAT volume is too small to give up the space"));
        }
        // the allocation bitmap: follow the root folder to its entry
        let clu_lba = |c: u32| heap + (((c - 2) as u64) << spcs);
        let fat_next = |dev: &mut KDev, c: u32| -> Result<u32, String> {
            let off = fat_off * 512 + c as u64 * 4;
            let mut s = [0u8; 512];
            dev.read(off / 512, &mut s).map_err(|_| String::from("FAT read"))?;
            Ok(le32(&s, (off % 512) as usize))
        };
        let mut bitmap: Option<(u32, u64)> = None;
        let mut c = root;
        'outer: for _ in 0..64 {
            let mut cl = vec![0u8; 512 << spcs];
            dev.read(clu_lba(c), &mut cl).map_err(|_| String::from("root folder read"))?;
            for e in cl.chunks(32) {
                if e[0] == 0 {
                    break 'outer;
                }
                if e[0] == 0x81 && e[1] & 1 == 0 {
                    bitmap = Some((le32(e, 20), le64(e, 24)));
                    break 'outer;
                }
            }
            c = fat_next(dev, c)?;
            if !(2..0xFFFF_FFF7).contains(&c) {
                break;
            }
        }
        let (bm_first, bm_len) = bitmap.ok_or("the exFAT allocation bitmap was not found")?;
        // the bitmap's sectors, in cluster order
        let mut bm_secs = Vec::new();
        let mut c = bm_first;
        let need = bm_len.div_ceil(512);
        while (bm_secs.len() as u64) < need {
            for k in 0..(1u64 << spcs) {
                bm_secs.push(clu_lba(c) + k);
            }
            // contiguous allocations leave the FAT entry 0 (NoFatChain): take the next cluster
            let nx = fat_next(dev, c)?;
            c = if (2..0xFFFF_FFF7).contains(&nx) { nx } else { c + 1 };
        }
        for idx in new_cc..cc {
            let byte = idx as u64 / 8;
            let s = bm_secs[(byte / 512) as usize];
            let mut sec = [0u8; 512];
            dev.read(s, &mut sec).map_err(|_| String::from("bitmap read"))?;
            if sec[(byte % 512) as usize] & (1 << (idx % 8)) != 0 {
                return Err(format!(
                    "files use the last {} MiB of the exFAT volume (cluster {}), where the integrity tags must go -- move them, or free that much space at the end, then run the plan again",
                    (vol_len - l) / 2048,
                    idx + 2
                ));
            }
        }
        let mut boot = vec![0u8; 11 * 512];
        dev.read(0, &mut boot).map_err(|_| String::from("boot region read"))?;
        boot[72..80].copy_from_slice(&l.to_le_bytes());
        boot[92..96].copy_from_slice(&new_cc.to_le_bytes());
        boot[112] = 0xFF;
        let mut info = [0u8; 64];
        info[0] = 2;
        info[8..16].copy_from_slice(&vol_len.to_le_bytes());
        info[16..20].copy_from_slice(&cc.to_le_bytes());
        return Ok(Fit::Shrink("exFAT", exfat_region(&boot), info, vol_len - l));
    }
    if bs[510] == 0x55 && bs[511] == 0xAA && le16(&bs, 11) == 512 {
        let spc = bs[13] as u64;
        let reserved = le16(&bs, 14) as u64;
        let nfats = bs[16] as u64;
        let tot16 = le16(&bs, 19) as u64;
        let fatsz = le32(&bs, 36) as u64;
        if tot16 != 0 || le16(&bs, 22) != 0 || spc == 0 {
            return Err(String::from("only FAT32 and exFAT data volumes can be encrypted"));
        }
        let tot = le32(&bs, 32) as u64;
        if tot <= l {
            return Ok(Fit::Fits("FAT32"));
        }
        let data = reserved + nfats * fatsz;
        let cc = (tot - data) / spc;
        let new_cc = (l - data) / spc;
        if new_cc < 65525 {
            return Err(String::from("after making room this FAT32 volume would be too small to stay FAT32"));
        }
        for c in (new_cc + 2)..(cc + 2) {
            let off = reserved * 512 + c * 4;
            let mut s = [0u8; 512];
            dev.read(off / 512, &mut s).map_err(|_| String::from("FAT read"))?;
            if le32(&s, (off % 512) as usize) & 0x0FFF_FFFF != 0 {
                return Err(format!(
                    "files use the last {} MiB of the FAT32 volume (cluster {c}), where the integrity tags must go -- free that space at the end, then run the plan again",
                    (tot - l) / 2048
                ));
            }
        }
        let mut w = Vec::new();
        let mut b0 = bs;
        b0[32..36].copy_from_slice(&(l as u32).to_le_bytes());
        w.push((0u64, b0));
        let bk = le16(&bs, 50) as u64;
        let fsinfo = le16(&bs, 48) as u64;
        if bk != 0 && bk < reserved {
            w.push((bk, b0));
        }
        for fi in [fsinfo, if bk != 0 { bk + fsinfo } else { 0 }] {
            if fi != 0 && fi < reserved {
                let mut s = [0u8; 512];
                dev.read(fi, &mut s).map_err(|_| String::from("FSInfo read"))?;
                if &s[0..4] == b"RRaA" {
                    s[488..496].copy_from_slice(&[0xFF; 8]); // free count + next free: unknown
                    w.push((fi, s));
                }
            }
        }
        let mut info = [0u8; 64];
        info[0] = 1;
        info[8..16].copy_from_slice(&tot.to_le_bytes());
        return Ok(Fit::Shrink("FAT32", w, info, tot - l));
    }
    Err(String::from("no FAT32 or exFAT volume at the start of this drive"))
}

/// The boot-region writes that give a shrunk filesystem its old size back.
fn fs_restore(dev: &mut KDev, info: &[u8; 64]) -> Result<Vec<(u64, [u8; 512])>, Error> {
    let mut bs = [0u8; 512];
    dev.read(0, &mut bs)?;
    match info[0] {
        2 => {
            let mut boot = vec![0u8; 11 * 512];
            dev.read(0, &mut boot)?;
            boot[72..80].copy_from_slice(&info[8..16]);
            boot[92..96].copy_from_slice(&info[16..20]);
            boot[112] = 0xFF;
            Ok(exfat_region(&boot))
        },
        1 => {
            let mut b0 = bs;
            b0[32..36].copy_from_slice(&(le64(info, 8) as u32).to_le_bytes());
            let mut w = vec![(0u64, b0)];
            let bk = le16(&bs, 50) as u64;
            if bk != 0 && bk < le16(&bs, 14) as u64 {
                w.push((bk, b0));
            }
            Ok(w)
        },
        _ => Ok(Vec::new()),
    }
}

// ── commands ─────────────────────────────────────────────────────────────

fn mib(sectors: u64) -> u64 {
    sectors / 2048
}

fn slot_list(h: &Header) -> String {
    let mut v: Vec<String> = h
        .slots
        .iter()
        .map(|s| match s.kind {
            SlotKind::User => s.name.clone(),
            SlotKind::Kem => format!("{} (granted)", s.name),
            SlotKind::Recovery => String::from("recovery code"),
        })
        .collect();
    v.dedup();
    v.join(", ")
}

fn status() -> String {
    let mut out = String::new();
    if drives().is_empty() {
        out.push_str("crypt: no drive LingOS can encrypt was found (lingfs on a RAM disk?)\n");
    }
    for d in drives().iter() {
        let lay = Layout::for_region(d.dev.n);
        let place = match d.dev.b {
            Backing::Disk(id) => format!("{} disk, sector {}", id.kind(), d.dev.first),
            Backing::AtaSlave => format!("second IDE disk, sector {}", d.dev.first),
            Backing::RawPrimary => format!("primary disk, sector {}", d.dev.first),
        };
        let what = if d.system { String::from("system (lingfs)") } else { format!("data (media/{})", d.media.clone().unwrap_or_default()) };
        match (&d.hdr, &d.vol) {
            (None, _) => out.push_str(&format!("{:8} {what}: plain, {} MiB ({place})\n", d.name, mib(d.dev.n))),
            (Some(h), None) => out.push_str(&format!("{:8} {what}: {}, LOCKED -- slots: {}\n", d.name, h.state.name(), slot_list(h))),
            (Some(_), Some(v)) => {
                let conv = match v.mode {
                    Mode::Cipher => String::new(),
                    Mode::Encrypting(b) => format!(", encrypting {}%", b * 100 / v.lay.l),
                    Mode::Decrypting(b) => format!(", decrypting {}%", b * 100 / v.lay.l),
                };
                let task = match &d.task {
                    Task::Failed(m) => format!("\n         conversion STOPPED: {m}"),
                    Task::Converting => {
                        let (b, us) = d.conv_stats;
                        if us > 0 { format!(" ({} MB/s)", b / us.max(1)) } else { String::new() }
                    },
                    Task::Idle => String::new(),
                };
                out.push_str(&format!(
                    "{:8} {what}: {}{conv}{task}, unlocked -- slots: {}; usable {} of {} MiB; signed header gen {}; journal {} sectors written, {} tags repaired; bad sectors: {}\n",
                    d.name,
                    v.hdr.state.name(),
                    slot_list(&v.hdr),
                    mib(v.lay.l),
                    mib(v.lay.n),
                    v.hdr.generation,
                    v.stats.journal_sectors,
                    v.stats.repaired,
                    if v.bad.is_empty() { String::from("none") } else { format!("{:?}", v.bad) }
                ));
            },
        }
        let _ = lay;
    }
    out
}

fn bench_rate(dev: &mut KDev, n: u64) -> u64 {
    let t0 = crate::arch::timer::now_us();
    let mut buf = vec![0u8; 256 * 512];
    let mut lba = 0;
    while lba < n {
        let k = 256.min(n - lba);
        if dev.read(lba, &mut buf[..k as usize * 512]).is_err() {
            return 0;
        }
        lba += k;
    }
    let dt = crate::arch::timer::now_us().saturating_sub(t0).max(1);
    n * 512 / dt // bytes per us = MB/s
}

fn plan(name: &str) -> String {
    let Some(i) = find(name) else { return format!("crypt: no drive called {name} -- `crypt status` lists them\n") };
    let d = &drives()[i];
    if let Some(h) = &d.hdr {
        return format!("crypt: the {name} drive is already {} (slots: {})\n", h.state.name(), slot_list(h));
    }
    let Some(lay) = Layout::for_region(d.dev.n) else { return format!("crypt: the {name} drive is too small to encrypt (needs 32 MiB)\n") };
    let mut dev = d.dev;
    let mut out = format!("crypt plan {name} -- nothing is written by this command\n");
    out.push_str(&format!(
        "  region: {} MiB; usable after encryption: {} MiB; given up: {} MiB ({:.1}%: one 16-byte tag per sector, 4 header copies, journals, aux area)\n",
        mib(lay.n),
        mib(lay.l),
        mib(lay.overhead()),
        lay.overhead() as f64 * 100.0 / lay.n as f64
    ));
    out.push_str(&format!(
        "  layout: data 0..{} | header copies at {} {} {} {} | tags {}..{} | journal {} | aux {}\n",
        lay.l,
        lay.hdr[0],
        lay.hdr[1],
        lay.hdr[2],
        lay.hdr[3],
        lay.tags,
        lay.tags + lay.tag_sectors,
        lay.journal,
        lay.aux
    ));
    if d.system {
        use crate::fs::lingfs::objects::SLOT_SECTORS;
        let need = 2 * SLOT_SECTORS as u64;
        if lay.l < need {
            return out + &format!("  REFUSED: lingfs needs {need} sectors, only {} would be usable\n", lay.l);
        }
        let pre = collect_preauth();
        out.push_str(&format!(
            "  lingfs uses sectors 0..{need}; the rest of the region is free. {} sign-in files ({} bytes) go to the plaintext pre-sign-in store.\n",
            pre.len(),
            pre.values().map(|v| v.len()).sum::<usize>()
        ));
    } else {
        match fs_fit(&mut dev, lay.l) {
            Ok(Fit::Fits(k)) => out.push_str(&format!("  {k} volume already ends before sector {}: no resize needed\n", lay.l)),
            Ok(Fit::Shrink(k, _, _, by)) => out.push_str(&format!("  {k} volume is shrunk by {} MiB first (that space at its end is free)\n", mib(by))),
            Err(e) => return out + &format!("  REFUSED: {e}\n"),
        }
    }
    // accounts that will be able to unlock it
    let me = crate::keyring::user();
    let mut users_ok = Vec::new();
    let mut users_no = Vec::new();
    for (u, is_dir) in list_files("users") {
        if is_dir {
            continue;
        }
        if Some(&u) == me.as_ref() || read_lingfs(&user_ek_path(&u)).is_some() {
            users_ok.push(u);
        } else {
            users_no.push(u);
        }
    }
    out.push_str(&format!("  key slots: {} + the recovery code\n", users_ok.join(", ")));
    if !users_no.is_empty() {
        out.push_str(&format!(
            "  NOTE: {} never signed in with this LingOS: they get a slot the first time they sign in after someone unlocked the drives\n",
            users_no.join(", ")
        ));
    }
    let rate = bench_rate(&mut dev, 8192.min(lay.l)).max(1);
    let secs = lay.l * 512 * 3 / (rate * 1_000_000).max(1); // read + write + crypt
    out.push_str(&format!("  time: about {} min at {rate} MB/s (the drive stays usable meanwhile; a power cut just resumes)\n", secs / 60 + 1));
    if !d.system {
        out.push_str("  NOTE: once encrypted, other systems (Debian, Windows) can no longer read this drive.\n");
    }
    out.push_str("  BACK UP this drive first. Then: crypt encrypt ");
    out.push_str(name);
    out.push_str(" yes\n");
    out
}

fn encrypt(name: &str) -> String {
    let Some(i) = find(name) else { return format!("crypt: no drive called {name}\n") };
    if drives()[i].hdr.is_some() {
        return format!("crypt: the {name} drive is already encrypted\n");
    }
    let Some(user) = crate::keyring::user() else { return String::from("crypt: sign in at the desktop first (your keyring holds the drive key)\n") };
    if !is_admin(&user) {
        return format!("crypt: only an administrator (group wheel) can encrypt drives; {user} is not one\n");
    }
    let p = plan(name);
    if p.contains("REFUSED") {
        return p;
    }
    // one recovery code serves every drive: reuse it when one exists
    if read_lingfs("diskcrypt/recovery.pub").is_some() {
        return start_encrypt(i, None);
    }
    let code = rand32();
    unsafe { *(&raw mut PENDING) = Some((String::from(name), code)) };
    let text = recovery::encode(&code);
    let last = String::from(text.rsplit('-').next().unwrap_or(""));
    format!(
        "{p}\nYOUR RECOVERY CODE (shown once -- write it down or print it, keep it away from this computer):\n\n    {text}\n\nIt opens the drives if every password is forgotten. Nothing has been written yet.\nWhen it is saved, type:  crypt confirm {last}\n"
    )
}

fn confirm(arg: &str) -> String {
    let Some((name, code)) = (unsafe { (*(&raw const PENDING)).clone() }) else { return String::from("crypt: nothing is waiting for confirmation\n") };
    let text = recovery::encode(&code);
    let last = text.rsplit('-').next().unwrap_or("");
    if !arg.trim().eq_ignore_ascii_case(last) {
        return String::from("crypt: that is not the last group of the recovery code shown -- nothing done\n");
    }
    unsafe { *(&raw mut PENDING) = None };
    let Some(i) = find(&name) else { return String::from("crypt: the drive went away\n") };
    start_encrypt(i, Some(code))
}

fn is_admin(user: &str) -> bool {
    let mut g = [0u8; 32];
    let n = crate::fs::users::group_of(user, &mut g).unwrap_or(0);
    if &g[..n] == b"wheel" || user == "root" {
        return true;
    }
    // a desktop with no wheel account at all (accounts made in the greeter are
    // "users"): every account there is its own administrator
    !list_files("users").iter().any(|(u, d)| {
        let mut g = [0u8; 32];
        !*d && crate::fs::users::group_of(u, &mut g).is_some_and(|n| &g[..n] == b"wheel")
    })
}

fn start_encrypt(i: usize, code: Option<[u8; 32]>) -> String {
    let Some(user) = crate::keyring::user() else { return String::from("crypt: sign in first\n") };
    let Some(master) = crate::keyring::master() else { return String::from("crypt: the keyring is locked\n") };
    let name = drives()[i].name.clone();
    let mut dev = drives()[i].dev;
    let Some(lay) = Layout::for_region(dev.n) else { return String::from("crypt: too small\n") };
    // the recovery key pair (new code, or the existing public key)
    let rec_ek = match code {
        Some(c) => {
            let Some(seed) = recovery::seed(&c, |p, s| recovery::argon2id(p, s)) else { return String::from("crypt: out of memory for the recovery KDF\n") };
            let ek = header::kem_public(&seed);
            let _ = crate::fs::lingfs::write_path_any("diskcrypt/recovery.pub", &ek);
            ek
        },
        None => read_lingfs("diskcrypt/recovery.pub").unwrap_or_default(),
    };
    let dk = rand32();
    let uuid = rand16();
    let mut h = Header::new(uuid, &lay, &name, if drives()[i].system { header::FLAG_SYSTEM } else { 0 });
    h.put_slot(Slot::user(&user, &master, &uuid, rand16(), &dk));
    for (u, is_dir) in list_files("users") {
        if is_dir || u == user {
            continue;
        }
        if let Some(ek) = read_lingfs(&user_ek_path(&u)) {
            if let Ok(s) = Slot::kem(SlotKind::Kem, &u, &ek, rand32(), &uuid, rand16(), &dk) {
                h.put_slot(s);
            }
        }
    }
    match Slot::kem(SlotKind::Recovery, "recovery", &rec_ek, rand32(), &uuid, rand16(), &dk) {
        Ok(s) => h.put_slot(s),
        Err(_) => return String::from("crypt: the recovery public key is damaged -- nothing done\n"),
    }
    let mut out = String::new();
    if drives()[i].system {
        // the pre-auth store first: from the moment the header exists, sign-in reads it
        let s = store();
        s.files = collect_preauth();
        unsafe { SYS = 0 };
        if !save_store() {
            return String::from("crypt: could not write the pre-sign-in store -- nothing done\n");
        }
        out.push_str(&format!("crypt: {} sign-in files copied to the pre-sign-in store\n", s.files.len()));
    } else {
        match fs_fit(&mut dev, lay.l) {
            Ok(Fit::Fits(_)) => {},
            Ok(Fit::Shrink(k, w, info, by)) => {
                if let Some(m) = drives()[i].media.clone() {
                    let _ = crate::fs::media::flush(&format!("media/{m}"));
                    crate::fs::media::unmount_name(&m);
                }
                if let Err(e) = patch::apply(&mut dev, lay.aux, &w) {
                    return format!("crypt: shrinking the {k} volume failed ({e:?}); it was left as it was or finishes at the next boot\n");
                }
                h.fs_info = info;
                out.push_str(&format!("crypt: {k} volume shrunk by {} MiB\n", mib(by)));
            },
            Err(e) => return format!("crypt: refused: {e}\n"),
        }
        if let Some(m) = drives()[i].media.clone() {
            let _ = crate::fs::media::flush(&format!("media/{m}"));
            crate::fs::media::unmount_name(&m);
        }
    }
    match Volume::create(dev, h, &dk) {
        Ok(v) => {
            remember_dk(uuid, dk);
            drives()[i].hdr = Some(v.hdr.clone());
            drives()[i].vol = Some(v);
            drives()[i].task = Task::Converting;
            if drives()[i].system {
                unsafe { SYS = 2 };
            } else {
                mount_media(i);
            }
            out.push_str(&format!("crypt: encrypting the {name} drive in place -- `crypt status` shows progress; it goes on after a restart once you sign in\n"));
        },
        Err(e) => {
            if drives()[i].system {
                unsafe { SYS = 0 };
            }
            out.push_str(&format!("crypt: could not start ({e:?}) -- the drive is unchanged\n"));
            if !drives()[i].system {
                mount_media_plain(i);
            }
        },
    }
    out
}

fn mount_media_plain(i: usize) {
    let d = &drives()[i];
    if let Some(m) = d.media.clone() {
        let dev = match d.dev.b {
            Backing::Disk(id) => crate::fs::media::Device::Disk(id),
            _ => crate::fs::media::Device::AtaSlave,
        };
        let _ = crate::fs::media::mount_part_keep(dev, &m, d.dev.first as u32);
    }
}

fn recover(name: &str, code: &str) -> String {
    let Some(i) = find(name) else { return format!("crypt: no drive called {name}\n") };
    let Some(h) = drives()[i].hdr.clone() else { return format!("crypt: the {name} drive is not encrypted\n") };
    let Some(c) = recovery::decode(code) else { return String::from("crypt: that is not a valid recovery code (check for typos)\n") };
    let Some(seed) = recovery::seed(&c, |p, s| recovery::argon2id(p, s)) else { return String::from("crypt: out of memory\n") };
    let Some(dk) = h.open_with_kem(SlotKind::Recovery, None, &seed) else { return String::from("crypt: the recovery code does not open this drive\n") };
    remember_dk(h.uuid, dk);
    if drives()[i].vol.is_none() {
        if let Err(e) = unlock_drive(i, dk, None) {
            return format!("crypt: unlock failed: {e}\n");
        }
    }
    let mut out = format!("crypt: the {name} drive is unlocked with the recovery code\n");
    if let (Some(u), Some(m)) = (crate::keyring::user(), crate::keyring::master()) {
        ensure_user_slots(&u, &m);
        out.push_str(&format!("crypt: {u}'s key slot was renewed -- the normal sign-in unlocks it again\n"));
    }
    out
}

fn decrypt(name: &str, caller: &str) -> String {
    let Some(i) = find(name) else { return format!("crypt: no drive called {name}\n") };
    if drives()[i].vol.is_none() {
        return format!("crypt: the {name} drive is not unlocked (or not encrypted)\n");
    }
    if !is_admin(caller) {
        return format!("crypt: only an administrator can decrypt drives; {caller} is not one\n");
    }
    match with_vol(i, |v| v.begin_decrypt()) {
        Some(Ok(())) => {
            drives()[i].hdr = drives()[i].vol.as_ref().map(|v| v.hdr.clone());
            drives()[i].task = Task::Converting;
            format!("crypt: decrypting the {name} drive in place (resumable; it stays usable)\n")
        },
        r => format!("crypt: could not start: {:?}\n", r.map(|x| x.err())),
    }
}

/// Re-check every sector, then name the files the bad ones belong to.
fn verify(name: &str) -> String {
    let Some(i) = find(name) else { return format!("crypt: no drive called {name}\n") };
    if drives()[i].vol.is_none() {
        return String::from("crypt: unlock the drive first\n");
    }
    let t0 = crate::arch::timer::now_us();
    let bad = with_vol(i, |v| v.verify_all(|_, _| {})).unwrap_or(Ok(Vec::new())).unwrap_or_default();
    let dt = crate::arch::timer::now_us().saturating_sub(t0) / 1000;
    let mut out = format!("crypt verify {name}: {} bad sector(s) in {dt} ms{}\n", bad.len(), if bad.is_empty() { String::new() } else { format!(": {bad:?}") });
    report_bad(i, &bad);
    if bad.is_empty() {
        return out;
    }
    // which files: read each one; a file holding a bad sector fails to read
    let mut hit = Vec::new();
    if drives()[i].system {
        walk_lingfs("", &mut hit, 0);
    } else if let Some(m) = drives()[i].media.clone() {
        walk_media(&format!("media/{m}"), &mut hit, 0);
    }
    if hit.is_empty() {
        out.push_str("  no file reads through them (free space or filesystem metadata)\n");
    }
    for f in hit {
        out.push_str(&format!("  damaged file: {f}\n"));
    }
    out
}

fn walk_lingfs(dir: &str, hit: &mut Vec<String>, depth: u32) {
    if depth > 12 {
        return;
    }
    for (n, is_dir) in list_files(dir) {
        let p = if dir.is_empty() { n.clone() } else { format!("{dir}/{n}") };
        if p == "dev" || p == "bin" {
            continue;
        }
        if is_dir {
            walk_lingfs(&p, hit, depth + 1);
        } else if let Some(sz) = crate::fs::lingfs::file_size(&p) {
            let mut b = vec![0u8; sz.max(1)];
            if crate::fs::lingfs::read_file_all(&p, &mut b).is_err() {
                hit.push(p);
            }
        }
    }
}

fn walk_media(dir: &str, hit: &mut Vec<String>, depth: u32) {
    if depth > 16 {
        return;
    }
    for (n, is_dir, size) in crate::fs::media::list(dir) {
        let p = format!("{dir}/{n}");
        if is_dir {
            walk_media(&p, hit, depth + 1);
        } else if let Some(r) = crate::fs::media::open_range(&p) {
            let mut buf = vec![0u8; 64 * 1024];
            let mut off = 0u64;
            while off < size as u64 {
                let k = (size as u64 - off).min(buf.len() as u64) as usize;
                if !r.read_at(off, &mut buf[..k]) {
                    hit.push(p.clone());
                    break;
                }
                off += k as u64;
            }
        }
    }
}

/// Sequential read MB/s raw vs through the volume, and an in-place rewrite
/// (the same bytes written back) through the volume or raw.
fn bench(name: &str) -> String {
    let Some(i) = find(name) else { return format!("crypt: no drive called {name}\n") };
    let n = 32768u64; // 16 MiB
    let mut raw = drives()[i].dev;
    let raw_r = bench_rate(&mut raw, n);
    let mut out = format!("crypt bench {name}: raw sequential read {raw_r} MB/s");
    if drives()[i].vol.is_some() {
        let r = with_vol(i, |v| {
            let mut buf = vec![0u8; 128 * 512];
            let t0 = crate::arch::timer::now_us();
            let mut lba = 0;
            while lba < n {
                if v.read(lba, &mut buf).is_err() {
                    return (0, 0);
                }
                lba += 128;
            }
            let t1 = crate::arch::timer::now_us();
            let mut lba = 0;
            while lba < n / 4 {
                if v.read(lba, &mut buf).is_err() || v.write(lba, &buf).is_err() {
                    return (0, 0);
                }
                lba += 128;
            }
            let _ = v.flush();
            let t2 = crate::arch::timer::now_us();
            (n * 512 / (t1 - t0).max(1), (n / 4) * 512 / (t2 - t1).max(1))
        });
        let (r, w) = r.unwrap_or((0, 0));
        out.push_str(&format!(", decrypted read {r} MB/s, encrypted rewrite {w} MB/s (read + journal + data + tags)\n"));
    } else {
        let mut buf = vec![0u8; 128 * 512];
        let t1 = crate::arch::timer::now_us();
        let mut lba = 0;
        while lba < n / 4 {
            if raw.read(lba, &mut buf).is_err() || raw.write(lba, &buf).is_err() {
                break;
            }
            lba += 128;
        }
        let t2 = crate::arch::timer::now_us();
        out.push_str(&format!(", raw rewrite {} MB/s\n", (n / 4) * 512 / (t2 - t1).max(1)));
    }
    out
}

/// `crypt ...` (Terminal and SSH).
pub fn command(arg: &str, caller: &str) -> String {
    let w: Vec<&str> = arg.split_whitespace().collect();
    match w.as_slice() {
        [] | ["status"] => status(),
        ["plan", d] => plan(d),
        ["encrypt", d, "yes"] => encrypt(d),
        ["encrypt", d] => format!("crypt: run `crypt plan {d}` first, then `crypt encrypt {d} yes`\n"),
        ["confirm", c] => confirm(c),
        ["resume"] => {
            let mut n = 0;
            for d in drives().iter_mut() {
                if d.vol.as_ref().is_some_and(|v| v.mode != Mode::Cipher) {
                    d.task = Task::Converting;
                    n += 1;
                }
            }
            format!("crypt: {n} conversion(s) running\n")
        },
        ["recover", "all", code @ ..] => {
            let names: Vec<String> = drives().iter().filter(|d| d.hdr.is_some()).map(|d| d.name.clone()).collect();
            names.iter().map(|n| recover(n, &code.join(""))).collect()
        },
        ["recover", d, code @ ..] => recover(d, &code.join("")),
        ["decrypt", d, "yes"] => decrypt(d, caller),
        ["decrypt", d] => format!("crypt: `crypt decrypt {d} yes` turns the drive back into plaintext (resumable)\n"),
        ["verify", d] => verify(d),
        ["bench", d] => bench(d),
        _ => String::from(
            "usage: crypt status | plan <drive> | encrypt <drive> yes | confirm <last code group> | resume | recover <drive|all> <code> | decrypt <drive> yes | verify <drive> | bench <drive>\n",
        ),
    }
}

/// `adduser <name> <password>` (SSH / Terminal, administrators): make an
/// account -- or set a new password on one, as when it was forgotten. With
/// the drives unlocked the account gets its keyring and key slots at once.
pub fn adduser(arg: &str, caller: &str) -> String {
    let w: Vec<&str> = arg.split_whitespace().collect();
    let [name, pw] = w.as_slice() else { return String::from("usage: adduser <name> <password>\n") };
    if !is_admin(caller) {
        return format!("adduser: {caller} is not an administrator\n");
    }
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') || pw.len() < 4 {
        return String::from("adduser: letters, digits, _ and - only; a password of 4+ characters\n");
    }
    if crate::fs::users::create(name, pw, "", "", "", "", "users") {
        format!("adduser: {name} is ready\n")
    } else {
        format!("adduser: could not save {name}\n")
    }
}
