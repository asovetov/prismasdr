// Эксперимент: после заливки — не выходить из bitbang (как ошибочный вариант) и слать a5 в bitbang.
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
    osa.start_sdr_raw(osa_sdr::FPGA_FW, 6).expect("start");
    // как в DLL после a5: poll loop с Read и 5ms sleep ×0xC8
    osa.write_raw(&[0xa5, 0x00, 0x00]).expect("a5");
    let mut raw = vec![0u8; 16384]; let t = Instant::now(); let mut shown = 0; let mut st = osa_sdr::SampleStream::new(); let mut tot = 0;
    let mut iter = 0;
    while t.elapsed() < Duration::from_millis(1500) && iter < 200 && st.info.is_none() {
        iter += 1;
        if let Ok((n, _)) = osa.read_chunk(&mut raw, 50) { if n > 0 { tot += n; st.push_packet(&raw[..n]); let _ = st.drain_samples(); if n > 2 && shown < 6 { shown += 1; eprintln!("  [{n}] {:02x?}", &raw[..n.min(40)]); } } }
        std::thread::sleep(Duration::from_millis(5));
    }
    eprintln!("итог {tot} info={:?} iter={iter}", st.info.as_ref().map(|i| (i.version, i.flags)));
}
