//! Horizon's own Spotify player (the `local` ops): a queue of track uris, and
//! for each track the path librespot takes -- the track's audio files from
//! spclient's metadata, the file's AES key over the access point, its CDN
//! address from storage-resolve, the file itself, AES-128-CTR decrypted,
//! Spotify's 0xa7-byte header skipped, Ogg Vorbis decoded as it goes into a
//! streamed sound on the mixer's music voice (drivers/sfx.rs).

use super::pb;
use super::{eng, log, Engine};
use crate::drivers::sfx;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

const AUDIO_AESIV: [u8; 16] = [0x72, 0xe0, 0x67, 0xfb, 0xdd, 0xcb, 0xcf, 0x77, 0xeb, 0xe8, 0xbc, 0x64, 0x3f, 0x63, 0x0d, 0x93];
const OGG_HEADER_END: usize = 0xa7;

#[derive(Default, Clone)]
pub struct Local {
    pub playing: bool,
    pub active: bool,
    pub uri: String,
    pub name: String,
    pub artists: String,
    pub album: String,
    pub cover: String,
    pub duration: u32,
    pub pos: u32,
    pub pos_at: u64,
    pub volume: u16,
}

impl Local {
    pub fn now_ms(&self) -> u32 {
        let extra = if self.playing && self.pos_at > 0 { crate::arch::timer::now_ms().saturating_sub(self.pos_at) as u32 } else { 0 };
        (self.pos + extra).min(self.duration.max(self.pos))
    }
    fn at(&mut self, pos: u32, playing: bool) {
        self.pos = pos;
        self.pos_at = crate::arch::timer::now_ms();
        self.playing = playing;
    }
}

#[derive(Default)]
pub struct Player {
    pub queue: Vec<String>,
    pub idx: usize,
    pub shuffle: bool,
    pub repeat: bool,
    /// the sfx stream of the track that sounds
    pub stream: Option<usize>,
    pub rate: u32,
    /// all of the track is decoded into the stream
    pub complete: bool,
    /// bumps on every load: a slower load that was overtaken stops
    pub gen: u64,
    pub loading: bool,
    /// playback should start once enough is decoded
    pub want_play: bool,
    pub started: bool,
    pub note: String,
    /// songs in a row that would not load (a few, then it stops instead of racing down the list)
    pub fails: u32,
}

/// base62 track id -> its 16-byte gid
pub fn gid_of(id: &str) -> Option<[u8; 16]> {
    const A: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let mut v: u128 = 0;
    for c in id.bytes() {
        let d = A.iter().position(|&x| x == c)? as u128;
        v = v.checked_mul(62)?.checked_add(d)?;
    }
    Some(v.to_be_bytes())
}

fn id_of(uri: &str) -> &str {
    uri.rsplit(':').next().unwrap_or("")
}

fn hex(b: &[u8]) -> String {
    super::hex(b)
}

/// A `local` op from Horizon.
pub fn command(e: &mut Engine, v: &serde_json::Value) {
    let cmd = v["cmd"].as_str().unwrap_or("");
    let p = &mut e.player;
    match cmd {
        "play" => {
            if p.stream.is_some() && sfx::music_sample() == p.stream && !sfx::music_playing() {
                sfx::pause_music();
            } else if p.stream.is_none() && !p.queue.is_empty() && !p.loading {
                let i = p.idx;
                start_load(e, i);
                return;
            }
            p.want_play = true;
            // paused by another app's music: our song goes back on the voice where it was
            if p.started && p.stream.is_some() && sfx::music_sample() != p.stream {
                let at = e.local.now_ms() as f64 / 1000.0;
                if let Some(s) = p.stream {
                    if sfx::play(s, 1.0, 0.0, false, 1.0, true).is_some() {
                        sfx::seek_music(at);
                    }
                }
            }
            let pos = e.local.now_ms();
            e.local.at(pos, true);
        },
        "pause" => {
            if sfx::music_playing() && sfx::music_sample() == p.stream {
                sfx::pause_music();
            }
            p.want_play = false;
            let pos = e.local.now_ms();
            e.local.at(pos, false);
        },
        "next" => skip(e, 1),
        "prev" => {
            // like the apps: back to the start unless it has only just begun
            if e.local.now_ms() > 3000 {
                seek(e, 0);
            } else {
                skip(e, -1);
            }
        },
        "seek" => seek(e, v["ms"].as_u64().unwrap_or(0) as u32),
        "volume" => {
            let pct = v["pct"].as_u64().unwrap_or(50).min(100) as u32;
            e.local.volume = (pct * 65535 / 100) as u16;
            sfx::set_music_volume(pct as f32 / 100.0);
        },
        "shuffle" => {
            p.shuffle = v["on"].as_bool().unwrap_or(false);
            if p.shuffle && p.queue.len() > p.idx + 2 {
                // the songs after this one, in another order
                let mut rest: Vec<String> = p.queue.drain(p.idx + 1..).collect();
                let mut out = Vec::with_capacity(rest.len());
                while !rest.is_empty() {
                    let mut r = [0u8; 4];
                    crate::crypto::random_bytes(&mut r);
                    out.push(rest.swap_remove(u32::from_le_bytes(r) as usize % rest.len()));
                }
                p.queue.extend(out);
            }
        },
        "repeat" => p.repeat = v["on"].as_bool().unwrap_or(false),
        "activate" => e.local.active = true,
        // Horizon's Refresh: browse answers are fetched again (partner.rs keeps them a few minutes)
        "refresh" => super::partner::forget(e.id),
        "load" => {
            e.player.fails = 0;
            let ctx = v["context"].as_str().unwrap_or("").to_string();
            let track = v["track"].as_str().unwrap_or("").to_string();
            let tracks: Vec<String> = v["tracks"].as_array().map(|a| a.iter().filter_map(|t| t.as_str().map(String::from)).collect()).unwrap_or_default();
            e.local.active = true;
            if ctx.is_empty() || !tracks.is_empty() {
                let mut q = tracks;
                if q.is_empty() && !track.is_empty() {
                    q.push(track.clone());
                }
                let i = q.iter().position(|t| *t == track).unwrap_or(0);
                e.player.queue = q;
                start_load(e, i);
            } else {
                // an album / playlist: its songs from the Web API first
                let id = e.id;
                e.player.gen += 1;
                let g = e.player.gen;
                e.player.loading = true;
                e.local.uri = track.clone();
                let _ = crate::coro::spawn(
                    "lingspot_ctx",
                    false,
                    Box::new(move || {
                        let q = context_tracks(id, &ctx);
                        let Some(e) = eng(id) else { return };
                        if e.player.gen != g {
                            return;
                        }
                        e.player.loading = false;
                        let mut q = q;
                        if q.is_empty() && !track.is_empty() {
                            q.push(track.clone());
                        }
                        let i = q.iter().position(|t| *t == track).unwrap_or(0);
                        e.player.queue = q;
                        start_load(e, i);
                    }),
                );
            }
        },
        _ => {},
    }
}

fn seek(e: &mut Engine, ms: u32) {
    let p = &e.player;
    if p.stream.is_some() && sfx::music_sample() == p.stream {
        sfx::seek_music(ms as f64 / 1000.0);
    }
    let playing = e.local.playing;
    e.local.at(ms.min(e.local.duration.max(ms)), playing);
}

fn skip(e: &mut Engine, d: i64) {
    let n = e.player.queue.len() as i64;
    if n == 0 {
        return;
    }
    let mut i = e.player.idx as i64 + d;
    if i >= n {
        if !e.player.repeat {
            stop(e);
            return;
        }
        i = 0;
    }
    if i < 0 {
        i = 0;
    }
    start_load(e, i as usize);
}

pub fn stop(e: &mut Engine) {
    if e.player.stream.is_some() && sfx::music_sample() == e.player.stream {
        sfx::stop_music();
    }
    if let Some(s) = e.player.stream.take() {
        sfx::release(s);
    }
    e.player.gen += 1;
    e.player.loading = false;
    let pos = e.local.now_ms();
    e.local.at(pos, false);
}

/// The engine loop's turn: start playing once enough is decoded, next song at the end.
pub fn tick(e: &mut Engine) {
    let Some(s) = e.player.stream else { return };
    let rate = e.player.rate.max(1) as usize;
    if !e.player.started && e.player.want_play && (sfx::stream_end(s) >= rate * 2 || e.player.complete) {
        let vol = e.local.volume as f32 / 65535.0;
        sfx::set_music_volume(vol);
        if sfx::play(s, 1.0, 0.0, false, 1.0, true).is_some() {
            e.player.started = true;
            e.player.fails = 0;
            e.player.note.clear();
            e.local.at(0, true);
            log(&format!("player: playing {}", e.local.uri));
        }
    }
    if e.player.started {
        // the clock follows the mixer
        if sfx::music_sample() == Some(s) {
            let pos = (sfx::music_pos() * 1000.0) as u32;
            let playing = sfx::music_playing();
            e.local.at(pos, playing);
        } else if e.player.complete && e.local.playing && sfx::music_sample().is_some() {
            // another app's music took the voice: ours is paused, not skipped
            let pos = e.local.pos;
            e.local.at(pos, false);
        } else if e.player.complete && e.local.playing && (e.local.pos as u64 + 2500) * rate as u64 / 1000 >= sfx::stream_end(s) as u64 {
            // the voice ran to the end of the song
            skip(e, 1);
        } else if e.local.playing && sfx::music_sample().is_none() {
            // decoding fell behind the voice: carry on from where it stopped
            let at = e.local.pos as f64 / 1000.0;
            if (e.player.complete || sfx::stream_end(s) as f64 / rate as f64 > at + 2.0) && sfx::play(s, 1.0, 0.0, false, 1.0, true).is_some() {
                sfx::seek_music(at);
            }
        }
    }
}

/// Load the queue's song `i` (a green thread of its own).
pub fn start_load(e: &mut Engine, i: usize) {
    stop(e);
    let Some(uri) = e.player.queue.get(i).cloned() else { return };
    e.player.idx = i;
    e.player.gen += 1;
    e.player.loading = true;
    e.player.want_play = true;
    e.player.started = false;
    e.player.complete = false;
    e.local.uri = uri.clone();
    e.local.active = true;
    e.local.at(0, false);
    let id = e.id;
    let g = e.player.gen;
    let spawned = crate::coro::spawn(
        "lingspot_load",
        false,
        Box::new(move || {
            if let Err(why) = load(id, g, &uri) {
                log(&format!("player: {uri}: {why}"));
                if let Some(e) = eng(id) {
                    if e.player.gen == g {
                        e.player.fails += 1;
                        // a song that cannot play: the next one (three in a row: something else is
                        // wrong, and the person is told instead)
                        if e.player.fails < 3 && e.player.idx + 1 < e.player.queue.len() {
                            let n = e.player.idx + 1;
                            start_load(e, n);
                        } else {
                            stop(e);
                        }
                        e.player.note = why;
                    }
                }
            }
        }),
    );
    if spawned == 0 {
        e.player.loading = false;
    }
}

fn current(id: i64, g: u64) -> Result<&'static mut Engine, String> {
    match eng(id) {
        Some(e) if e.player.gen == g => Ok(e),
        _ => Err(String::from("overtaken")),
    }
}

/// What a song is, from its spclient metadata (protobuf Track: name 2, album 3 {name 2,
/// cover_group 17 {image 1 {file_id 1, size 2}}, cover 9}, artist 4 {name 2}, duration 7 sint32).
#[derive(Default, Clone)]
pub struct Meta {
    pub name: String,
    pub artists: String,
    pub album: String,
    pub cover: String,
    pub duration: u32,
}

pub fn meta_of(t: &[u8]) -> Meta {
    let mut m = Meta { name: pb::get_str(t, 2), ..Default::default() };
    m.artists = pb::get_all_b(t, 4).iter().map(|a| pb::get_str(a, 2)).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(", ");
    if let Some(al) = pb::get_b(t, 3) {
        m.album = pb::get_str(al, 2);
        // the default (300 px) picture first, else the first there is
        let mut imgs: Vec<&[u8]> = pb::get_b(al, 17).map(|cg| pb::get_all_b(cg, 1)).unwrap_or_default();
        if imgs.is_empty() {
            imgs = pb::get_all_b(al, 9);
        }
        let pick = imgs.iter().find(|i| pb::get_n(i, 2).unwrap_or(0) == 0).or(imgs.first());
        if let Some(fid) = pick.and_then(|i| pb::get_b(i, 1)) {
            m.cover = format!("https://i.scdn.co/image/{}", hex(fid));
        }
    }
    let z = pb::get_n(t, 7).unwrap_or(0);
    m.duration = ((z >> 1) as i64 ^ -((z & 1) as i64)).max(0) as u32;
    m
}

/// A song's metadata (protobuf Track) and its audio files from spclient's extended-metadata, what
/// librespot 0.8 and Spotify's own players ask: BatchedEntityRequest { entity_request 2 { entity_uri
/// 1, query 2 { extension_kind 1 } } } for TRACK_V4 (10) and AUDIO_FILES (5). The old
/// /metadata/4/track answers names but, for many songs, no files any more.
fn track_ext(id: i64, uri: &str) -> Result<(Vec<u8>, Vec<(Vec<u8>, u64)>), String> {
    let mut er = pb::W::new();
    er.str(1, uri);
    for kind in [10u64, 5] {
        let mut q = pb::W::new();
        q.uint(1, kind);
        er.msg(2, &q);
    }
    let mut req = pb::W::new();
    req.msg(2, &er);
    let (code, b) = spclient_call(id, "POST", "/extended-metadata/v0/extended-metadata", "application/x-protobuf", &req.done())?;
    if code != 200 {
        return Err(format!("extended metadata: HTTP {code}"));
    }
    let (mut track, mut files) = (Vec::new(), Vec::new());
    // BatchedExtensionResponse.extended_metadata 2 { extension_kind 2, extension_data 3 { extension_data 3 (Any) { value 2 } } }
    for arr in pb::get_all_b(&b, 2) {
        let Some(v) = pb::path(arr, &[3, 3, 2]) else { continue };
        match pb::get_n(arr, 2).unwrap_or(0) {
            10 => track = v.to_vec(),
            // AudioFilesExtensionResponse.files 1 { file 1 { file_id 1, format 2 } }
            5 => files.extend(pb::get_all_b(v, 1).iter().filter_map(|x| pb::get_b(x, 1)).filter_map(|x| Some((pb::get_b(x, 1)?.to_vec(), pb::get_n(x, 2).unwrap_or(0))))),
            _ => {},
        }
    }
    Ok((track, files))
}

/// A song's metadata by uri (spclient), for the Connect view of what another device plays.
pub fn track_meta(id: i64, uri: &str) -> Option<Meta> {
    let gid = gid_of(id_of(uri))?;
    let (code, meta) = spclient_get(id, &format!("/metadata/4/track/{}?market=from_token", hex(&gid)), "application/x-protobuf").ok()?;
    (code == 200).then(|| meta_of(&meta))
}

/// The songs of an album, playlist or artist uri: spclient's context-resolve (what Spotify's
/// own players and librespot use), else the Web API.
pub fn context_tracks(id: i64, ctx: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok((200, b)) = spclient_get(id, &format!("/context-resolve/v1/{ctx}"), "application/json") {
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&b) {
            for page in v["pages"].as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
                for t in page["tracks"].as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
                    if let Some(u) = t["uri"].as_str() {
                        if u.starts_with("spotify:track:") && out.len() < 500 {
                            out.push(String::from(u));
                        }
                    }
                }
            }
        }
        if !out.is_empty() {
            return out;
        }
    }
    let Ok(tok) = super::token(id) else { return out };
    let cid = id_of(ctx);
    let (path, items, field) = if ctx.contains(":album:") {
        (format!("/v1/albums/{cid}/tracks?limit=50"), "items", None)
    } else if ctx.contains(":playlist:") {
        (format!("/v1/playlists/{cid}/tracks?limit=100&fields=items(track(uri))"), "items", Some("track"))
    } else if ctx.contains(":artist:") {
        (format!("/v1/artists/{cid}/top-tracks"), "tracks", None)
    } else {
        return out;
    };
    let (code, body) = super::web::api(&tok, "GET", &path, "");
    if code != 200 {
        return out;
    }
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) {
        if let Some(a) = v[items].as_array() {
            for it in a {
                let t = match field {
                    Some(f) => &it[f],
                    None => it,
                };
                if let Some(u) = t["uri"].as_str() {
                    if u.starts_with("spotify:track:") {
                        out.push(String::from(u));
                    }
                }
            }
        }
    }
    out
}

fn spclient_get(id: i64, path: &str, accept: &str) -> Result<(u16, Vec<u8>), String> {
    spclient_call(id, "GET", path, accept, b"")
}

fn spclient_call(id: i64, method: &str, path: &str, accept: &str, body: &[u8]) -> Result<(u16, Vec<u8>), String> {
    let tok = super::token(id)?;
    let host = super::spclient(id);
    let ct = eng(id).map(|e| e.client_token.clone()).unwrap_or_default();
    let mut headers = format!("Authorization: Bearer {tok}\nclient-token: {ct}\nAccept: {accept}\nUser-Agent: {}", super::web::user_agent());
    if !body.is_empty() {
        headers.push_str("\nContent-Type: application/x-protobuf");
    }
    let (code, _, b) = crate::lingsock::request_bytes(method, &format!("https://{host}{path}"), &headers, body)?;
    Ok((code, b))
}

fn load(id: i64, g: u64, uri: &str) -> Result<(), String> {
    let tid = id_of(uri);
    if !uri.starts_with("spotify:track:") {
        return Err(String::from("only songs play in Horizon (not episodes)"));
    }
    let gid = gid_of(tid).ok_or("not a track id")?;
    // what it is and its audio files; the old metadata address when the new one has no answer
    let (mut meta, mut files) = track_ext(id, uri).unwrap_or_else(|why| {
        log(&format!("player: {why}"));
        (Vec::new(), Vec::new())
    });
    if meta.is_empty() {
        let (code, m) = spclient_get(id, &format!("/metadata/4/track/{}?market=from_token", hex(&gid)), "application/x-protobuf")?;
        if code != 200 {
            return Err(format!("track metadata: HTTP {code}"));
        }
        meta = m;
    }
    {
        let m = meta_of(&meta);
        let e = current(id, g)?;
        e.local.name = m.name;
        e.local.artists = m.artists;
        e.local.album = m.album;
        e.local.cover = m.cover;
        e.local.duration = m.duration;
    }
    fn collect(t: &[u8], files: &mut Vec<(Vec<u8>, u64)>) {
        for f in pb::get_all_b(t, 12) {
            if let Some(fid) = pb::get_b(f, 1) {
                // (protobuf leaves a zero out: no format field is format 0, Ogg 96)
                files.push((fid.to_vec(), pb::get_n(f, 2).unwrap_or(0)));
            }
        }
    }
    collect(&meta, &mut files);
    // not available as this recording: the same song from another release (Track.alternative 13)
    let mut alt_gid = None;
    if files.is_empty() {
        for alt in pb::get_all_b(&meta, 13) {
            let ag: Option<[u8; 16]> = pb::get_b(alt, 1).and_then(|b| b.try_into().ok());
            collect(alt, &mut files);
            if files.is_empty() {
                if let Some(ag) = ag {
                    if let Ok((m, f)) = track_ext(id, &format!("spotify:track:{}", id62(&ag))) {
                        files = f;
                        collect(&m, &mut files);
                    }
                }
            }
            if !files.is_empty() {
                alt_gid = ag;
                break;
            }
        }
    }
    // Ogg Vorbis, 160 kbit/s first (then 320, then 96)
    let pick = [1u64, 2, 0]
        .iter()
        .find_map(|want| files.iter().find(|f| f.1 == *want))
        .ok_or_else(|| format!("Spotify offers no Ogg Vorbis file for this song ({} other files)", files.len()))?
        .clone();
    let fid = pick.0;
    // its key, over the access point (a substitute's own id when Spotify refuses the song's)
    let key = match (audio_key(id, g, &fid, &gid), alt_gid) {
        (Err(_), Some(ag)) => audio_key(id, g, &fid, &ag)?,
        (r, _) => r?,
    };
    // where it is
    let (code, sr) = spclient_get(id, &format!("/storage-resolve/files/audio/interactive/{}", hex(&fid)), "application/x-protobuf")?;
    if code != 200 {
        return Err(format!("storage-resolve: HTTP {code}"));
    }
    let urls: Vec<String> = pb::get_all_b(&sr, 2).iter().map(|u| String::from_utf8_lossy(u).into_owned()).collect();
    let mut why = String::from("no CDN address");
    for u in urls.iter().take(3) {
        match stream(id, g, u, Some(&key)) {
            Ok(()) => return Ok(()),
            // once it sounds, another address would start the song over
            Err(e) if current(id, g)?.player.stream.is_some() => return Err(e),
            Err(e) => why = e,
        }
    }
    Err(why)
}

/// 16-byte gid -> base62 track id
fn id62(g: &[u8; 16]) -> String {
    const A: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let mut v = u128::from_be_bytes(*g);
    let mut out = [b'0'; 22];
    for c in out.iter_mut().rev() {
        *c = A[(v % 62) as usize];
        v /= 62;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The first piece is small (some 6 s of music), so the song starts while the rest comes in.
const FIRST_PIECE: usize = 128 * 1024;
const PIECE: usize = 512 * 1024;

/// AES-128-CTR from byte `at` of the file on (`at` a multiple of 16).
pub(super) fn decrypt_at(key: &[u8; 16], at: usize, data: &mut [u8]) {
    let iv = u128::from_be_bytes(AUDIO_AESIV).wrapping_add(at as u128 / 16).to_be_bytes();
    super::zeroconf::aes128_ctr(key, &iv, data);
}

/// Fetch the file in pieces (HTTP ranges), decrypting and decoding each as it lands.
/// `key` None: a plain Ogg file (`spotify ogg <url>`, the test without an account).
pub(super) fn stream(id: i64, g: u64, url: &str, key: Option<&[u8; 16]>) -> Result<(), String> {
    let skip = if key.is_some() { OGG_HEADER_END } else { 0 };
    let mut dec = Decoder::default();
    let mut at = 0usize;
    let mut tries = 0;
    loop {
        current(id, g)?;
        let want = if at == 0 { FIRST_PIECE } else { PIECE };
        let r = crate::lingsock::request_bytes("GET", url, &format!("User-Agent: {}\nRange: bytes={at}-{}", super::web::user_agent(), at + want - 1), b"");
        let (code, head, mut b) = match r {
            Ok(x) if x.0 == 200 || x.0 == 206 || x.0 == 416 => x,
            Ok((c, _, _)) if at == 0 || tries >= 3 => return Err(format!("CDN: HTTP {c}")),
            Err(e) if at == 0 || tries >= 3 => return Err(e),
            // a hiccup in the middle of the song: the same piece again
            _ => {
                tries += 1;
                crate::coro::sleep_ms(400);
                continue;
            },
        };
        tries = 0;
        if code == 416 {
            break;
        }
        // "Content-Range: bytes 0-131071/4381234"
        let total = head
            .lines()
            .find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case("content-range")).and_then(|(_, v)| v.rsplit('/').next()?.trim().parse::<usize>().ok()));
        if b.is_empty() || (code == 200 && at > 0) {
            break;
        }
        if let Some(k) = key {
            decrypt_at(k, at, &mut b);
        }
        let got = b.len();
        let piece = if at == 0 { b.get(skip..).unwrap_or(&[]) } else { &b[..] };
        if at == 0 && !piece.starts_with(b"OggS") {
            return Err(String::from("the decrypted file is not Ogg (wrong key?)"));
        }
        dec.feed(id, g, piece)?;
        at += got;
        // (a 200 is the whole file: a server without ranges)
        if code == 200 || total.is_some_and(|t| at >= t) || at % 16 != 0 {
            break;
        }
    }
    dec.finish(id, g)
}

/// The file's AES key: RequestKey (file id, track gid, sequence, 0) -> AesKey.
fn audio_key(id: i64, g: u64, fid: &[u8], gid: &[u8; 16]) -> Result<[u8; 16], String> {
    let e = current(id, g)?;
    let seq = e.key_seq;
    e.key_seq += 1;
    let mut req = Vec::with_capacity(42);
    req.extend_from_slice(fid);
    req.extend_from_slice(gid);
    req.extend_from_slice(&seq.to_be_bytes());
    req.extend_from_slice(&[0, 0]);
    let Some(ap) = e.ap.as_mut() else { return Err(String::from("no access point session")) };
    if !ap.send(super::ap::CMD_REQUEST_KEY, &req) {
        return Err(String::from("could not ask for the song's key"));
    }
    let t0 = crate::arch::timer::now_ms();
    loop {
        let e = current(id, g)?;
        if let Some(i) = e.keys.iter().position(|k| k.0 == seq) {
            let (_, r) = e.keys.remove(i);
            return r.ok_or_else(|| String::from("Spotify refused the song's key"));
        }
        if crate::arch::timer::now_ms().saturating_sub(t0) > 4000 {
            return Err(String::from("no answer for the song's key"));
        }
        crate::coro::sleep_ms(20);
    }
}

/// Ogg pages -> Vorbis packets -> PCM pushed into a streamed sound, a piece of the file at a time.
#[derive(Default)]
struct Decoder {
    /// bytes not yet a whole page
    raw: Vec<u8>,
    /// the packet a page ended in the middle of
    cur: Vec<u8>,
    serial: Option<u32>,
    heads: Vec<Vec<u8>>,
    v: Option<Box<Vorbis>>,
}

struct Vorbis {
    ident: crate::codec::vorbis::header::IdentHeader,
    setup: crate::codec::vorbis::header::SetupHeader,
    pwr: crate::codec::vorbis::audio::PreviousWindowRight,
    s: usize,
    buf: Vec<i16>,
}

impl Decoder {
    fn feed(&mut self, id: i64, g: u64, data: &[u8]) -> Result<(), String> {
        self.raw.extend_from_slice(data);
        let raw = core::mem::take(&mut self.raw);
        let mut off = 0usize;
        while off + 27 <= raw.len() {
            if &raw[off..off + 4] != b"OggS" {
                match raw[off + 1..].windows(4).position(|w| w == b"OggS") {
                    Some(p) => {
                        off += 1 + p;
                        continue;
                    },
                    None => {
                        off = raw.len() - 3;
                        break;
                    },
                }
            }
            let nseg = raw[off + 26] as usize;
            let table = off + 27;
            if table + nseg > raw.len() {
                break;
            }
            let size: usize = raw[table..table + nseg].iter().map(|&l| l as usize).sum();
            let mut body = table + nseg;
            if body + size > raw.len() {
                break;
            }
            let sn = u32::from_le_bytes([raw[off + 14], raw[off + 15], raw[off + 16], raw[off + 17]]);
            if *self.serial.get_or_insert(sn) == sn {
                for k in 0..nseg {
                    let l = raw[table + k] as usize;
                    self.cur.extend_from_slice(&raw[body..body + l]);
                    body += l;
                    if l < 255 {
                        let p = core::mem::take(&mut self.cur);
                        self.packet(id, g, p)?;
                    }
                }
            }
            off = table + nseg + size;
        }
        self.raw = raw[off..].to_vec();
        Ok(())
    }

    fn packet(&mut self, id: i64, g: u64, p: Vec<u8>) -> Result<(), String> {
        use crate::codec::vorbis::{audio, header, samples};
        let Some(v) = self.v.as_mut() else {
            self.heads.push(p);
            if self.heads.len() == 3 {
                let ident = header::read_header_ident(&self.heads[0]).map_err(|_| String::from("bad Vorbis ident header"))?;
                let setup = header::read_header_setup(&self.heads[2], ident.audio_channels, (ident.blocksize_0, ident.blocksize_1)).map_err(|_| String::from("bad Vorbis setup header"))?;
                let e = current(id, g)?;
                let rate = ident.audio_sample_rate;
                let s = sfx::stream_open(rate, ident.audio_channels >= 2);
                e.player.stream = Some(s);
                e.player.rate = rate;
                e.player.loading = false;
                self.v = Some(Box::new(Vorbis { ident, setup, pwr: audio::PreviousWindowRight::new(), s, buf: Vec::with_capacity(16384) }));
            }
            return Ok(());
        };
        if let Ok(x) = audio::read_audio_packet_generic::<samples::InterleavedSamples<i16>>(&v.ident, &v.setup, &p, &mut v.pwr) {
            if v.ident.audio_channels > 2 {
                for f in x.samples.chunks_exact(v.ident.audio_channels as usize) {
                    v.buf.push(f[0]);
                    v.buf.push(f[1]);
                }
            } else {
                v.buf.extend_from_slice(&x.samples);
            }
        }
        if v.buf.len() >= 16384 {
            current(id, g)?;
            sfx::stream_push(v.s, &v.buf);
            v.buf.clear();
            // the desktop and the other green threads get their turn
            crate::coro::sleep_ms(0);
        }
        Ok(())
    }

    fn finish(&mut self, id: i64, g: u64) -> Result<(), String> {
        let v = self.v.as_mut().ok_or("no Vorbis headers")?;
        let e = current(id, g)?;
        sfx::stream_push(v.s, &v.buf);
        sfx::stream_close(v.s);
        e.player.complete = true;
        if e.local.duration == 0 {
            e.local.duration = (sfx::stream_end(v.s) as u64 * 1000 / v.ident.audio_sample_rate.max(1) as u64) as u32;
        }
        Ok(())
    }
}

/// `spotify ogg <url>`: a plain Ogg Vorbis file through the same pieces, decoder and voice as a
/// song, on the engine that runs (the path to the speakers, checked without an account).
pub fn test_ogg(e: &mut Engine, url: &str) {
    stop(e);
    e.player.gen += 1;
    e.player.want_play = true;
    e.player.started = false;
    e.player.complete = false;
    e.player.queue.clear();
    e.local.uri = String::from(url);
    e.local.duration = 0;
    e.local.active = true;
    let (id, g, url) = (e.id, e.player.gen, String::from(url));
    let _ = crate::coro::spawn(
        "lingspot_test",
        false,
        Box::new(move || match stream(id, g, &url, None) {
            Ok(()) => log("player: test file decoded to its end"),
            Err(why) => log(&format!("player: test file: {why}")),
        }),
    );
}

/// `spotify selftest`: a file decrypted in pieces is the file decrypted whole; ids go both ways.
pub fn selftest() -> Result<(), String> {
    let key = [7u8; 16];
    let plain: Vec<u8> = (0..5000u32).map(|i| (i * 31 >> 3) as u8).collect();
    let mut whole = plain.clone();
    super::zeroconf::aes128_ctr(&key, &AUDIO_AESIV, &mut whole);
    let mut parts = plain;
    let (a, b) = parts.split_at_mut(2048);
    decrypt_at(&key, 0, a);
    decrypt_at(&key, 2048, b);
    if whole != parts {
        return Err(String::from("pieces decrypt differently"));
    }
    let t = "6rqhFgbbKwnb9MLmUQDhG6";
    match gid_of(t) {
        Some(g) if id62(&g) == t => Ok(()),
        _ => Err(String::from("track id round trip")),
    }
}
