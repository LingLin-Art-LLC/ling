//! YouTube sign-in the way a TV or a VR headset does it: Google's OAuth 2.0 device flow.
//!
//! LingOS shows a short code (and a QR code for `google.com/device`), the user approves it on
//! their phone, and LingOS keeps the refresh token -- sealed for that LingOS account -- and sends
//! `Authorization: Bearer <access token>` with YouTube's InnerTube `/player` requests.
//!
//! Why this OAuth client (checked 2026-11):
//! * Google restricted InnerTube OAuth in Nov 2024: a token only works with the InnerTube client
//!   of the app it was issued to (yt-dlp issue #11462, then removed its OAuth: PR #11558). The
//!   YouTube-on-TV client id works only with TVHTML5, whose answers are `signatureCipher`-ed (they
//!   need YouTube's player JavaScript, which LingOS does not run).
//! * The YouTube VR (Quest) app's own client id still issues device codes, and its tokens work with
//!   the ANDROID_VR InnerTube client -- the one LingOS already plays from, with plain stream
//!   addresses (ReVanced Extended's "Android VR (Auth)" client, Oct 2025, does exactly this).
//! * The id and "secret" are the YouTube VR app's public ones (shipped inside the app; an installed
//!   app's OAuth secret is not a secret). LingOS asks only for the `youtube` scope.
//!
//! The flow: `POST www.youtube.com/o/oauth2/device/code` -> user_code + device_code +
//! verification_url + interval + expires_in; `POST .../o/oauth2/token` with the device grant every
//! `interval` s (`authorization_pending` / `slow_down` / `access_denied` / `expired_token`) ->
//! refresh_token + access_token; the access token is refreshed (`grant_type=refresh_token`) a
//! minute before it runs out; sign-out revokes the refresh token at `oauth2.googleapis.com/revoke`.
//!
//! Stored at `home/<user>/Programs/Horizon/youtube-oauth` (a private path: `vfs::write` seals it
//! with the account's keyring key). The access token lives only in memory. Tokens are never logged.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use serde_json::{json, Value};

pub const CLIENT_ID: &str = "652469312169-4lvs9bnhr9lpns9v451j5oivd81vjvu1.apps.googleusercontent.com";
/// The YouTube VR app's public installed-app secret (see the module docs).
const CLIENT_SECRET: &str = "3fTWrBJI5Uojm1TK7_iJCW5Z";
const SCOPE: &str = "https://www.googleapis.com/auth/youtube";
const CODE_URL: &str = "https://www.youtube.com/o/oauth2/device/code?prettyPrint=false";
const TOKEN_URL: &str = "https://www.youtube.com/o/oauth2/token?prettyPrint=false";
const REVOKE_URL: &str = "https://oauth2.googleapis.com/revoke";
const DEVICE_GRANT: &str = "http://oauth.net/grant_type/device/1.0";
/// Where the user enters the code (what Google answers as `verification_url`).
pub const VERIFY_URL: &str = "https://www.google.com/device";
/// The ANDROID_VR app's User-Agent (the token requests come from "the app").
const VR_UA: &str = "com.google.android.apps.youtube.vr.oculus/1.65.10 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip";

fn log(m: &str) {
    crate::console_write(format!("[youtube] {m}\n").as_bytes());
}

fn now_ms() -> u64 {
    crate::arch::timer::now_ms()
}

fn path_for(u: &str) -> String {
    format!("home/{u}/Programs/Horizon/youtube-oauth")
}

// ── the stored sign-in ───────────────────────────────────────────────────────

struct Cred {
    user: String,
    /// "" = signed out.
    refresh: String,
    name: String,
    access: String,
    /// `now_ms` when `access` stops working (0 = none yet).
    access_until: u64,
    /// A refresh failed for want of the network: not again before this.
    retry_at: u64,
}

impl core::fmt::Debug for Cred {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Cred({}, signed in {}, access token {})", self.user, !self.refresh.is_empty(), !self.access.is_empty())
    }
}

static mut CRED: Option<Cred> = None;

/// The signed-in LingOS user's sign-in (read from the disk the first time); None while locked.
fn cur() -> Option<&'static mut Cred> {
    let u = crate::keyring::user()?;
    let st = unsafe { &mut *(&raw mut CRED) };
    if st.as_ref().is_none_or(|c| c.user != u) {
        let mut c = Cred { user: u.clone(), refresh: String::new(), name: String::new(), access: String::new(), access_until: 0, retry_at: 0 };
        if let Some(b) = crate::vfs::read(&path_for(&u)) {
            if let Ok(j) = serde_json::from_slice::<Value>(&b) {
                c.refresh = j.get("refresh_token").and_then(|v| v.as_str()).unwrap_or("").to_string();
                c.name = j.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
            }
        }
        *st = Some(c);
    }
    st.as_mut()
}

fn save(user: &str, refresh: &str, name: &str) -> bool {
    let _ = crate::vfs::mkdir(&format!("home/{user}/Programs"));
    let _ = crate::vfs::mkdir(&format!("home/{user}/Programs/Horizon"));
    let body = json!({"v": 1, "client": "android_vr", "refresh_token": refresh, "name": name});
    crate::vfs::write(&path_for(user), body.to_string().as_bytes())
}

pub fn signed_in() -> bool {
    cur().is_some_and(|c| !c.refresh.is_empty())
}

/// The account's name ("" when signed out or not known).
pub fn name() -> String {
    cur().filter(|c| !c.refresh.is_empty()).map(|c| c.name.clone()).unwrap_or_default()
}

// ── HTTP ─────────────────────────────────────────────────────────────────────

/// POST a JSON body to Google's token endpoints: (status, answer JSON).
fn post_json(url: &str, body: &Value) -> Result<(u16, Value), String> {
    let hdrs = format!("Content-Type: application/json\r\nUser-Agent: {VR_UA}\r\n");
    let mut why = String::new();
    for attempt in 0..2 {
        match crate::lingsock::request_full("POST", url, &hdrs, body.to_string().as_bytes(), 256 << 10) {
            Ok((status, _head, b)) => {
                let j = serde_json::from_slice::<Value>(&b).unwrap_or(Value::Null);
                return Ok((status, j));
            },
            Err(e) => {
                why = e;
                crate::coro::sleep_ms(400 + 600 * attempt);
            },
        }
    }
    Err(why)
}

fn jstr(j: &Value, k: &str) -> String {
    j.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string()
}

fn jnum(j: &Value, k: &str, d: u64) -> u64 {
    j.get(k).and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))).unwrap_or(d)
}

/// A new access token from the refresh token: (access token, seconds it lasts).
/// Err(true, ..): Google no longer takes the refresh token (revoked, or the password changed).
fn refresh_access(refresh: &str) -> Result<(String, u64), (bool, String)> {
    let body = json!({"client_id": CLIENT_ID, "client_secret": CLIENT_SECRET, "refresh_token": refresh, "grant_type": "refresh_token"});
    let (status, j) = post_json(TOKEN_URL, &body).map_err(|e| (false, e))?;
    let access = jstr(&j, "access_token");
    if status == 200 && !access.is_empty() {
        return Ok((access, jnum(&j, "expires_in", 3600)));
    }
    let err = jstr(&j, "error");
    Err((err == "invalid_grant" || err == "unauthorized_client", format!("Google answered HTTP {status} {err}")))
}

/// The `Authorization:` value for a signed-in InnerTube request ("Bearer ..."), refreshing the
/// access token first when it is (nearly) out. None: signed out, or no token could be had now.
pub fn bearer() -> Option<String> {
    let c = cur()?;
    if c.refresh.is_empty() {
        return None;
    }
    let t = now_ms();
    if c.access.is_empty() || t + 60_000 >= c.access_until {
        if t < c.retry_at {
            return None;
        }
        let refresh = c.refresh.clone();
        match refresh_access(&refresh) {
            Ok((a, secs)) => {
                // (the request may have taken a while: the state is the same user's still?)
                let c = cur()?;
                c.access = a;
                c.access_until = now_ms() + secs.max(120) * 1000;
                c.retry_at = 0;
            },
            Err((dead, e)) => {
                let c = cur()?;
                if dead {
                    log(&format!("the YouTube sign-in of {} no longer works ({e}): signed out", c.user));
                    c.refresh.clear();
                    c.name.clear();
                    c.access.clear();
                    let p = path_for(&c.user);
                    if crate::vfs::exists(&p) {
                        let _ = crate::vfs::delete(&p);
                    }
                } else {
                    log(&format!("could not refresh the YouTube sign-in: {e}"));
                    c.retry_at = now_ms() + 15_000;
                }
                return None;
            },
        }
    }
    let c = cur()?;
    Some(format!("Bearer {}", c.access))
}

/// Forget the sign-in (and its file) and revoke the refresh token at Google (in the background).
pub fn logout() -> bool {
    let Some(c) = cur() else { return false };
    let refresh = core::mem::take(&mut c.refresh);
    c.name.clear();
    c.access.clear();
    c.access_until = 0;
    let p = path_for(&c.user);
    let gone = !crate::vfs::exists(&p) || crate::vfs::delete(&p);
    if !refresh.is_empty() {
        let t = crate::coro::spawn_owned(
            "yt-revoke",
            false,
            "system",
            Box::new(move || {
                let body = format!("token={refresh}");
                match crate::lingsock::request_full("POST", REVOKE_URL, "Content-Type: application/x-www-form-urlencoded\r\n", body.as_bytes(), 64 << 10) {
                    Ok((200, _, _)) => log("YouTube sign-in revoked at Google"),
                    Ok((s, _, _)) => log(&format!("revoking the YouTube sign-in: Google answered HTTP {s}")),
                    Err(e) => log(&format!("revoking the YouTube sign-in: {e} (remove LingOS at myaccount.google.com/connections)")),
                }
            }),
        );
        if t == 0 {
            log("no memory to revoke the YouTube sign-in at Google");
        }
    }
    gone
}

// ── the account's name ───────────────────────────────────────────────────────

/// The first `key` anywhere in `v` (depth-first), as text (`simpleText`, `runs`, or a string).
fn find_text(v: &Value, key: &str, depth: u32) -> Option<String> {
    if depth > 40 {
        return None;
    }
    match v {
        Value::Object(m) => {
            if let Some(t) = m.get(key) {
                let s = match t {
                    Value::String(s) => Some(s.clone()),
                    _ => t.get("simpleText").and_then(|s| s.as_str()).map(|s| s.to_string()).or_else(|| {
                        t.get("runs").and_then(|r| r.as_array()).map(|r| r.iter().filter_map(|x| x.get("text").and_then(|s| s.as_str())).collect::<String>())
                    }),
                };
                if let Some(s) = s.filter(|s| !s.is_empty()) {
                    return Some(s);
                }
            }
            m.values().find_map(|x| find_text(x, key, depth + 1))
        },
        Value::Array(a) => a.iter().find_map(|x| find_text(x, key, depth + 1)),
        _ => None,
    }
}

/// "Name (@handle)" of the account an access token belongs to: InnerTube's account menu as the
/// VR app, else the Data API's own channel. None when neither says.
fn account_name(access: &str) -> Option<String> {
    let c = super::youtube::CLIENTS.iter().find(|c| c.name == "ANDROID_VR")?;
    let body = format!(
        r#"{{"context":{{"client":{{"clientName":"{}","clientVersion":"{}","hl":"en","gl":"US",{}}}}}}}"#,
        c.name, c.version, c.extra
    );
    let hdrs = format!(
        "Content-Type: application/json\r\nUser-Agent: {}\r\nX-YouTube-Client-Name: {}\r\nX-YouTube-Client-Version: {}\r\nAuthorization: Bearer {access}\r\n",
        c.user_agent, c.num, c.version
    );
    let url = format!("https://{}/youtubei/v1/account/account_menu?prettyPrint=false", super::youtube::API_HOST);
    if let Ok((200, _, b)) = crate::lingsock::request_full("POST", &url, &hdrs, body.as_bytes(), 2 << 20) {
        if let Ok(j) = serde_json::from_slice::<Value>(&b) {
            let n = find_text(&j, "accountName", 0);
            let h = find_text(&j, "channelHandle", 0);
            match (n, h) {
                (Some(n), Some(h)) => return Some(format!("{n} ({h})")),
                (Some(n), None) => return Some(n),
                (None, Some(h)) => return Some(h),
                _ => {},
            }
        }
    }
    let hdrs = format!("Authorization: Bearer {access}\r\nAccept: application/json\r\n");
    if let Ok((200, _, b)) = crate::lingsock::request_full("GET", "https://www.googleapis.com/youtube/v3/channels?part=snippet&mine=true", &hdrs, b"", 1 << 20) {
        if let Ok(j) = serde_json::from_slice::<Value>(&b) {
            let sn = j.pointer("/items/0/snippet")?;
            let t = sn.get("title").and_then(|v| v.as_str()).unwrap_or("");
            let h = sn.get("customUrl").and_then(|v| v.as_str()).unwrap_or("");
            return match (t.is_empty(), h.is_empty()) {
                (false, false) => Some(format!("{t} ({h})")),
                (false, true) => Some(t.to_string()),
                (true, false) => Some(h.to_string()),
                _ => None,
            };
        }
    }
    None
}

// ── the device flow ──────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Phase {
    /// Asking Google for a code.
    Asking,
    /// The code is shown; waiting for the phone.
    Code,
    Done,
    Failed,
    Expired,
}

struct Flow {
    id: u32,
    user: String,
    phase: Phase,
    code: String,
    url: String,
    /// `now_ms` when the code stops working.
    until: u64,
    /// The account's name (Done) or what went wrong (Failed).
    msg: String,
    cancel: bool,
}

static mut FLOW: Option<Flow> = None;
static mut NEXT: u32 = 1;

fn flow() -> Option<&'static mut Flow> {
    unsafe { (*(&raw mut FLOW)).as_mut() }
}

fn with(id: u32, f: impl FnOnce(&mut Flow)) {
    if let Some(fl) = flow().filter(|fl| fl.id == id) {
        f(fl);
    }
}

fn cancelled(id: u32) -> bool {
    flow().is_none_or(|fl| fl.id != id || fl.cancel)
}

/// Start a sign-in (a running one is dropped). The code comes a moment later: see [`state`].
pub fn start() -> Result<(), String> {
    let Some(user) = crate::keyring::user() else {
        return Err("sign in to LingOS first: the YouTube sign-in is sealed with your account's key".to_string());
    };
    let id = unsafe {
        let i = NEXT;
        NEXT += 1;
        i
    };
    unsafe {
        *(&raw mut FLOW) = Some(Flow { id, user: user.clone(), phase: Phase::Asking, code: String::new(), url: VERIFY_URL.to_string(), until: 0, msg: String::new(), cancel: false });
    }
    let t = crate::coro::spawn_owned("yt-signin", false, "system", Box::new(move || run(id, user)));
    if t == 0 {
        with(id, |f| {
            f.phase = Phase::Failed;
            f.msg = "no memory for the sign-in's task".to_string();
        });
        return Err("no memory for the sign-in's task".to_string());
    }
    Ok(())
}

pub fn cancel() {
    if let Some(f) = flow() {
        f.cancel = true;
    }
    unsafe { *(&raw mut FLOW) = None };
}

fn run(id: u32, user: String) {
    let mut dev = [0u8; 16];
    if !crate::crypto::random_bytes(&mut dev) {
        for (i, b) in dev.iter_mut().enumerate() {
            *b = (now_ms() >> (i % 8)) as u8 ^ (i as u8).wrapping_mul(97);
        }
    }
    let device_id: String = dev.iter().map(|b| format!("{b:02x}")).collect();
    let body = json!({"client_id": CLIENT_ID, "scope": SCOPE, "device_id": device_id, "device_model": "QUEST3"});
    let fail = |m: String| {
        log(&format!("sign-in: {m}"));
        with(id, |f| {
            f.phase = Phase::Failed;
            f.msg = m;
        });
    };
    let (status, j) = match post_json(CODE_URL, &body) {
        Ok(r) => r,
        Err(e) => return fail(format!("could not reach Google ({e})")),
    };
    let device_code = jstr(&j, "device_code");
    let user_code = jstr(&j, "user_code");
    if status != 200 || device_code.is_empty() || user_code.is_empty() {
        return fail(format!("Google did not hand out a sign-in code (HTTP {status} {})", jstr(&j, "error")));
    }
    let mut interval = jnum(&j, "interval", 5).clamp(2, 60) * 1000;
    let until = now_ms() + jnum(&j, "expires_in", 1800).clamp(60, 3600) * 1000;
    let url = Some(jstr(&j, "verification_url")).filter(|u| u.starts_with("https://")).unwrap_or_else(|| VERIFY_URL.to_string());
    with(id, |f| {
        f.phase = Phase::Code;
        f.code = user_code.clone();
        f.url = url;
        f.until = until;
    });
    log(&format!("sign-in: code shown for {user}, waiting for the phone"));
    let poll = json!({"client_id": CLIENT_ID, "client_secret": CLIENT_SECRET, "code": device_code, "grant_type": DEVICE_GRANT});
    loop {
        // the interval, in short naps (a cancel or a new sign-in is seen quickly)
        let wake = now_ms() + interval;
        while now_ms() < wake {
            if cancelled(id) {
                return;
            }
            crate::coro::sleep_ms(250);
        }
        if cancelled(id) {
            return;
        }
        if now_ms() >= until {
            with(id, |f| f.phase = Phase::Expired);
            log("sign-in: the code expired");
            return;
        }
        let (status, j) = match post_json(TOKEN_URL, &poll) {
            Ok(r) => r,
            Err(e) => {
                log(&format!("sign-in: polling Google: {e}"));
                continue;
            },
        };
        let refresh = jstr(&j, "refresh_token");
        if status == 200 && !refresh.is_empty() {
            let access = jstr(&j, "access_token");
            let secs = jnum(&j, "expires_in", 3600);
            if cancelled(id) {
                return;
            }
            let name = account_name(&access).unwrap_or_default();
            if crate::keyring::user().as_deref() != Some(user.as_str()) {
                return fail("the LingOS user changed (or locked) while signing in: sign in again".to_string());
            }
            if !save(&user, &refresh, &name) {
                return fail("could not store the sign-in (is your keyring unlocked?)".to_string());
            }
            if let Some(c) = cur() {
                c.refresh = refresh;
                c.name = name.clone();
                c.access = access;
                c.access_until = now_ms() + secs.max(120) * 1000;
                c.retry_at = 0;
            }
            log(&format!("sign-in: signed in for {user}{}", if name.is_empty() { String::new() } else { format!(" as {name}") }));
            with(id, |f| {
                f.phase = Phase::Done;
                f.msg = if name.is_empty() { "your Google account".to_string() } else { name };
                f.code.clear();
            });
            return;
        }
        match jstr(&j, "error").as_str() {
            "authorization_pending" => {},
            "slow_down" => interval += 5000,
            "access_denied" => return fail("the sign-in was declined on the phone".to_string()),
            "expired_token" => {
                with(id, |f| f.phase = Phase::Expired);
                return;
            },
            e => {
                if status >= 500 || status == 429 || status == 0 {
                    continue;
                }
                return fail(format!("Google refused the sign-in (HTTP {status} {e})"));
            },
        }
    }
}

/// The sign-in in progress (for the current LingOS user): (phase, code, url, seconds left, msg).
pub fn state() -> Option<(Phase, String, String, u64, String)> {
    let f = flow()?;
    if crate::keyring::user().as_deref() != Some(f.user.as_str()) {
        return None;
    }
    let left = f.until.saturating_sub(now_ms()) / 1000;
    if f.phase == Phase::Code && left == 0 {
        f.phase = Phase::Expired;
    }
    Some((f.phase, f.code.clone(), f.url.clone(), left, f.msg.clone()))
}

/// The address the QR code opens: the device page with the code filled in.
pub fn qr_url(url: &str, code: &str) -> String {
    format!("{url}?user_code={code}")
}

/// The QR code as text for a terminal (two rows a line, "▀▄█").
pub fn qr_text(text: &str) -> String {
    let Some((n, m)) = crate::walletrt::pure::qr_encode(text) else { return String::new() };
    let q = 2usize;
    let w = n + 2 * q;
    let dark = |x: usize, y: usize| x >= q && y >= q && x < n + q && y < n + q && m[(y - q) * n + (x - q)];
    let mut out = String::new();
    let mut y = 0;
    while y < w {
        for x in 0..w {
            // light-on-dark terminals: a dark module is a space, a light one a block
            let (a, b) = (!dark(x, y), y + 1 < w && !dark(x, y + 1));
            out.push(match (a, b) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        out.push('\n');
        y += 2;
    }
    out
}

pub fn phase_name(p: Phase) -> &'static str {
    match p {
        Phase::Asking => "wait",
        Phase::Code => "code",
        Phase::Done => "ok",
        Phase::Failed => "err",
        Phase::Expired => "expired",
    }
}

