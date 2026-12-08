//! The real screen and keyboard of this PC. Nothing is stored; the key tapped is F24.
#![cfg(windows)]
use ling_desk::engine::{Input, Io};
use ling_desk::host::StdIo;

#[test]
#[ignore = "needs an unlocked desktop session"]
fn capture_and_inject() {
    let mut io = StdIo::new(std::env::temp_dir(), 0);
    let mut px = Vec::new();
    let t = std::time::Instant::now();
    let (w, h) = io.capture(&mut px).expect("no screen");
    eprintln!("{w}x{h} in {:?}", t.elapsed());
    assert_eq!(px.len(), w * h);
    assert!(px.iter().any(|p| *p != px[0]));
    extern "system" {
        fn GetAsyncKeyState(vk: i32) -> i16;
    }
    const F24: i32 = 0x87;
    for down in [true, false] {
        io.inject(Input::Key { code: 0x76, ext: false, down });
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(unsafe { GetAsyncKeyState(F24) } < 0, down);
    }
}
