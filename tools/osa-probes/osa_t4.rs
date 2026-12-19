// Эксперимент: проверить, сколько времени занимают отдельные фазы заливки (по 16384) и их разброс.
#[path = "../src/osa_sdr.rs"]
#[allow(dead_code)]
mod osa_sdr;
#[path = "../src/osa103.rs"]
#[allow(dead_code)]
mod osa103;
use std::time::{Duration, Instant};
fn main() {
    let osa = osa103::Osa::open_all().expect("open");
    osa.ftdi_prepare_openhw().expect("prep");
    let t0 = Instant::now();
    osa.ctl_pub(0x0b, 0x0185);
    for (b, gap) in [(0x00u8, 10.0), (0x80, 20.0), (0x00, 15.0), (0x80, 50.0)] { osa.write_raw(&[b]).unwrap(); osa103::sleep_pub(gap); }
    eprintln!("битбанг установка: {:?}", t0.elapsed());
    let t1 = Instant::now();
    let mut buf = Vec::with_capacity(16384); let mut k = 0; let mut durs = vec![];
    for &byte in osa_sdr::FPGA_FW {
        for bit in (0..8).rev() { let v = (byte >> bit) & 1; buf.push(0x80 | v); buf.push(0x84 | v);
            if buf.len() == 16384 { let w = Instant::now(); osa.write_raw(&buf).unwrap(); durs.push(w.elapsed()); buf.clear(); k += 1; } }
    }
    if !buf.is_empty() { osa.write_raw(&buf).unwrap(); }
    eprintln!("заливка {k} чанков + хвост: {:?}; min {:?} max {:?}", t1.elapsed(), durs.iter().min(), durs.iter().max());
    let mut tail = Vec::new(); for _ in 0..64 { tail.push(0x85); tail.push(0x81); }
    let t2 = Instant::now(); osa.write_raw(&tail).unwrap(); eprintln!("хвост 128: {:?} (от начала {:?})", t2.elapsed(), t0.elapsed());
    osa103::sleep_pub(1.0); osa.ctl_pub(0x0b, 0x0105); osa.ctl_pub(0x0b, 0x0005);
    for _ in 0..6 { osa.ctl_pub(0x00, 0x0001); }
    eprintln!("всего до a5: {:?}", t0.elapsed());
    osa.write_raw(&[0xa5, 0x00, 0x00]).unwrap();
    let mut raw = vec![0u8; 16384]; let t = Instant::now(); let mut shown = 0;
    while t.elapsed() < Duration::from_secs(2) {
        if let Ok((n, _)) = osa.read_chunk(&mut raw, 100) { if n > 2 && shown < 5 { shown += 1; eprintln!("  [{n}] {:02x?}", &raw[..36]); } }
    }
    eprintln!("готово");
}
