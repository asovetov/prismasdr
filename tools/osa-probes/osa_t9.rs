// Эксперимент: вариант "старый AA-путь" из tools/osa-probe.c: 24 reset, baud 0, latency 2, 0185, 0105, 0005, затем блок init 5397440 (по 4096), 10 с, a5 → ожидаем «a5 02»? В захватах автора старого АА-пути кадры шли без 5a02.
#[path = "../src/osa_sdr.rs"]
#[allow(dead_code)]
mod osa_sdr;
#[path = "../src/osa103.rs"]
#[allow(dead_code)]
mod osa103;
use std::time::Duration;
fn main() {
    let osa = osa103::Osa::open_all().expect("open");
    for _ in 0..24 { osa.ctl_pub(0x00, 0x0000); }
    osa.ctl_pub(0x03, 0x0000);
    osa.ctl_pub(0x09, 0x0002);
    osa.ctl_pub(0x0b, 0x0185);
    osa.ctl_pub(0x0b, 0x0105);
    osa.ctl_pub(0x0b, 0x0005);
    let block = std::fs::read("/home/asovetov/proj/prismasdr/data/osa103-sdr-init.bin").expect("init");
    eprintln!("блок {} байт", block.len());
    for c in block.chunks(4096) { if let Err(e) = osa.write_raw(c) { eprintln!("write err {e}"); break; } }
    eprintln!("залит");
    std::thread::sleep(Duration::from_secs(5));
    osa.write_raw(&[0xa5, 0x00, 0x00]).unwrap();
    let mut raw = vec![0u8; 4096]; let t = std::time::Instant::now(); let mut tot = 0; let mut shown = 0; let mut st = osa_sdr::SampleStream::new();
    while t.elapsed() < Duration::from_secs(3) {
        if let Ok((n, _)) = osa.read_chunk(&mut raw, 100) { if n > 0 { tot += n; if shown < 6 { shown += 1; eprintln!("  [{n}] {:02x?}", &raw[..n.min(36)]); } st.push_packet(&raw[..n]); let s = st.drain_samples(); if !s.is_empty() { eprintln!("   samples {}", s.len()); } } }
    }
    eprintln!("итог {tot} info={:?} frames {}", st.info.as_ref().map(|i| i.version), st.frames_seen);
}
