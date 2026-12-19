// Эксперимент: повторить точную последовательность HDSDR: после 0005 — прочитать 266 f6, затем 6 purge, затем прочитать (1160), затем a5.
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
    osa.ctl_pub(0x0b, 0x0185);
    for (b, gap) in [(0x00u8, 10.0), (0x80, 20.0), (0x00, 15.0), (0x80, 50.0)] { osa.write_raw(&[b]).unwrap(); osa103::sleep_pub(gap); }
    let mut buf = Vec::with_capacity(16384);
    for &byte in osa_sdr::FPGA_FW { for bit in (0..8).rev() { let v = (byte >> bit) & 1; buf.push(0x80 | v); buf.push(0x84 | v);
        if buf.len() == 16384 { osa.write_raw(&buf).unwrap(); buf.clear(); } } }
    if !buf.is_empty() { osa.write_raw(&buf).unwrap(); }
    let mut tail = Vec::new(); for _ in 0..64 { tail.push(0x85); tail.push(0x81); }
    osa.write_raw(&tail).unwrap();
    osa103::sleep_pub(1.0);
    osa.ctl_pub(0x0b, 0x0105);
    osa.ctl_pub(0x0b, 0x0005);
    let mut raw = vec![0u8; 16384];
    osa103::sleep_pub(5.0);
    if let Ok((n, _)) = osa.read_chunk(&mut raw, 100) { eprintln!("после 0005 прочитано {n} байт: {:02x?}", &raw[..n.min(16)]); }
    for _ in 0..6 { osa.ctl_pub(0x00, 0x0001); }
    osa103::sleep_pub(5.0);
    if let Ok((n, _)) = osa.read_chunk(&mut raw, 100) { eprintln!("после purge прочитано {n} байт: {:02x?}", &raw[..n.min(16)]); }
    osa.write_raw(&[0xa5, 0x00, 0x00]).unwrap();
    let t = Instant::now(); let mut shown = 0; let mut st = osa_sdr::SampleStream::new(); let mut tot = 0;
    while t.elapsed() < Duration::from_secs(3) && st.info.is_none() {
        if let Ok((n, _)) = osa.read_chunk(&mut raw, 100) { if n > 0 { tot += n; st.push_packet(&raw[..n]); let _ = st.drain_samples(); if n > 2 && shown < 4 { shown += 1; eprintln!("  [{n}] {:02x?}", &raw[..n.min(36)]); } } }
    }
    eprintln!("итог {tot} info={:?}", st.info.as_ref().map(|i| (i.version, i.flags)));
}
