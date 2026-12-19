// Эксперимент: после полной заливки (как DLL) — сразу 0b 0105, 0005, purge 6, a5, затем ждать 5с и читать. Как раньше работало в start_sdr_raw+write a5.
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
    osa.start_sdr(osa_sdr::FPGA_FW).expect("start_sdr");
    eprintln!("start_sdr за {:?}", t0.elapsed());
    osa.write_raw(&[0xa5, 0x00, 0x00]).expect("a5");
    let mut raw = vec![0u8; 8192]; let mut st = osa_sdr::SampleStream::new();
    let t = Instant::now(); let mut tot = 0; let mut shown = 0;
    while t.elapsed() < Duration::from_secs(3) && st.info.is_none() {
        if let Ok((n, _)) = osa.read_chunk(&mut raw, 100) { if n > 0 { tot += n; st.push_packet(&raw[..n]); let _ = st.drain_samples(); if n > 2 && shown < 12 { shown += 1; eprintln!("  [{n}] @{:?}: {:02x?}", t.elapsed(), &raw[..n.min(60)]); } } }
    }
    eprintln!("итог {tot} info={:?}", st.info.as_ref().map(|i| (i.version, i.flags)));
}
