//! `desk_*`: LingDesk, the remote desktop (crates/ling-desk). The engine runs on its own
//! thread; the calls here lock it for a moment. See `ling_desk::api` for the list.
use super::{EvalResult, Interpreter, Value};
use ling_desk::api::{self, Canvas, Val, View};
use ling_desk::engine::{Desk, Io, PORT};
use ling_desk::host::{data_dir, device_name, Running, Shared, StdIo};
use ling_desk::keys;
use std::cell::RefCell;
use std::rc::Rc;

#[derive(Default)]
struct App {
    run: Option<Running>,
    view: View,
    #[cfg(windows)]
    keys: ling_desk::host::Keyboard,
}

thread_local! {
    static APP: RefCell<App> = RefCell::default();
}

fn to_val(v: &Value) -> Val {
    match v {
        Value::Number(n) => Val::Num(*n),
        Value::Bool(b) => Val::Num(*b as u8 as f64),
        other => Val::Str(other.to_string()),
    }
}

fn from_val(v: Val) -> Value {
    match v {
        Val::Num(n) => Value::Number(n),
        Val::Str(s) => Value::Str(s),
        Val::List(l) => Value::List(Rc::new(l.into_iter().map(from_val).collect())),
    }
}

/// The key file opened, or made the first time.
fn open(pass: &str, name: &str) -> Result<Running, String> {
    let mut io = StdIo::new(data_dir(), PORT);
    let key = match io.load("identity.key") {
        Some(f) => keys::open(&f, pass)?,
        None => {
            if let Some(p) = api::pass_problem(pass) {
                return Err(p.into());
            }
            let k = ling_crypto::lw::identity::IdentityKey::generate();
            let f = keys::seal(&k, pass).ok_or("not enough memory to seal the key")?;
            if !io.save("identity.key", &f) {
                return Err(format!("cannot write to {}", data_dir().display()));
            }
            k
        },
    };
    let name = if name.is_empty() { device_name() } else { name.to_string() };
    let desk = Desk::new(key, &name, &mut io);
    Ok(Running::start(desk, io))
}

impl Interpreter {
    /// `None` when `name` is not a `desk_*` builtin.
    pub(super) fn desk_builtin(&mut self, name: &str, args: &[Value]) -> Option<EvalResult> {
        if !api::NAMES.contains(&name) {
            return None;
        }
        let a: Vec<Val> = args.iter().map(to_val).collect();
        let text = |i: usize| a.get(i).map(Val::text).unwrap_or("").to_string();
        let r = APP.with(|app| {
            let app = &mut *app.borrow_mut();
            if name == "desk_key" {
                let n = match (&app.run, std::fs::read(data_dir().join("identity.key"))) {
                    (Some(_), _) => 3.0,
                    (_, Ok(f)) if keys::needs_pass(&f) => 2.0,
                    (_, Ok(_)) => 1.0,
                    _ => 0.0,
                };
                return Val::Num(n);
            }
            if name == "desk_open" {
                if app.run.is_none() {
                    // ML-DSA-87 wants more stack than a Ling program's thread may have left
                    let (p, n) = (text(0), text(1));
                    let t = std::thread::Builder::new().stack_size(16 << 20).spawn(move || open(&p, &n));
                    match t.map(|t| t.join()) {
                        Ok(Ok(Ok(r))) => app.run = Some(r),
                        Ok(Ok(Err(e))) => return Val::Str(e),
                        _ => return Val::Str("LingDesk could not start".into()),
                    }
                }
                return Val::Str(String::new());
            }
            let Some(run) = &app.run else { return Val::Num(0.0) };
            let mut g = run.lock();
            let Shared { desk, io } = &mut *g;
            match name {
                "desk_draw" => {
                    let mut gfx = self.gfx.borrow_mut();
                    let (w, h) = (gfx.width, gfx.height);
                    if gfx.buffer.len() < w * h {
                        return Val::Num(0.0);
                    }
                    let mut c = Canvas { px: &mut gfx.buffer, w, h, tag: crate::gfx::UNLIT };
                    Val::Num(app.view.draw(desk, &mut c, &a) as u8 as f64)
                },
                "desk_input" => {
                    #[cfg(windows)]
                    {
                        let hwnd = self.gfx.borrow().window.as_ref().map_or(0, |w| w.get_window_handle() as isize);
                        let front = super::window_is_foreground(hwnd);
                        app.keys.poll(desk, front && matches!(a.get(4), Some(Val::Num(n)) if *n != 0.0));
                        if !front {
                            return Val::Num(0.0);
                        }
                    }
                    app.view.pointer(desk, &a);
                    Val::Num(1.0)
                },
                _ => api::call(desk, io, name, &a).unwrap_or(Val::Num(0.0)),
            }
        });
        Some(Ok(from_val(r)))
    }
}
