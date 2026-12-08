//! Show a Dreamcast disc image's tracks and boot file: dc_disc image [out_dir]
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let mut d = ling_emu::dc::disc::Disc::open(&a[1]).unwrap();
    println!("gd-rom layout: {}", d.gd);
    for t in &d.tracks {
        println!("fad {:6} sectors {:6} data {}", t.fad, t.sectors, t.data);
    }
    let (ip, exe) = d.boot().unwrap();
    println!("{} · boot file {} bytes, starts {:02X?}", String::from_utf8_lossy(&ip[..0x90]), exe.len(), &exe[..32]);
    if let Some(dir) = a.get(2) {
        std::fs::write(format!("{dir}/ip.bin"), ip).unwrap();
        std::fs::write(format!("{dir}/boot.bin"), exe).unwrap();
    }
}
