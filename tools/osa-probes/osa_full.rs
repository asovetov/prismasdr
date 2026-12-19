// Полный цикл SDR после успешного подъёма (5a 02): стартовый кадр a2, 8 таблиц 05, частота 4a,
// затем 4 с замера потока; выводим все крупные пакеты первых 20.
#[path = "../src/osa_sdr.rs"]
#[allow(dead_code)]
mod osa_sdr;
#[path = "../src/osa103.rs"]
#[allow(dead_code)]
mod osa103;
use std::time::{Duration, Instant};
fn main() {
    let hz: u32 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(14_074_000);
    let osa = osa103::Osa::open_all().expect("open");
    osa.ftdi_prepare_openhw().expect("prep");
    let t0 = Instant::now();
    osa.start_sdr(osa_sdr::FPGA_FW).expect("start_sdr");
    eprintln!("заливка за {:?}", t0.elapsed());
    osa.write_raw(&[0xa5, 0x00, 0x00]).expect("a5");
    let mut raw = vec![0u8; 8192]; let mut st = osa_sdr::SampleStream::new();
    let t = Instant::now();
    let mut shown = 0;
    while t.elapsed() < Duration::from_secs(3) && st.info.is_none() {
        if let Ok((n, _)) = osa.read_chunk(&mut raw, 100) { if n > 0 {
            if n != 2 && shown < 6 { shown += 1; eprintln!("  pre [{n}] buf_before={}: {:02x?}", st.buf.len(), &raw[..n.min(40)]); }
            st.push_packet(&raw[..n]); let _ = st.drain_samples(); eprintln!("    after: buf={} frames={}", st.buf.len(), st.frames_seen); } }
    }
    eprintln!("5a 02: {:?}", st.info.as_ref().map(|i| (i.version, i.flags)));
    if st.info.is_none() { return; }
    let mut log = |tag: &str, n: usize, b: &[u8]| { if n > 2 { eprintln!("  {tag} [{n}]: {:02x?}", &b[..n.min(44)]); } };
    osa.send_body(&osa_sdr::pack(&osa_sdr::start_body())).expect("start");
    eprintln!("a2 отправлен");
    for slot in 0..8usize { std::thread::sleep(Duration::from_millis(1)); osa.send_body(&osa_sdr::table_body(slot)).expect("table"); }
    eprintln!("8 таблиц отправлены");
    std::thread::sleep(Duration::from_millis(1));
    osa.set_freq_sdr(hz).expect("freq");
    eprintln!("4a отправлен: {hz}");
    let t = Instant::now(); let mut bytes = 0usize; let mut samples = 0usize; let mut big = 0usize; let mut shown = 0;
    let mut nreads = 0; let mut n2 = 0u64; let mut szs: std::collections::HashMap<usize,u32> = std::collections::HashMap::new();
    while t.elapsed() < Duration::from_secs(4) {
        if let Ok((n, _)) = osa.read_chunk(&mut raw, 100) { if n > 0 { bytes += n; st.push_packet(&raw[..n]); let s = st.drain_samples(); samples += s.len();
            nreads += 1; if n==2 { n2 += 1; } else { let e = t.elapsed().as_millis() as u64; *szs.entry(n).or_insert(0u32) += 1; if n > 1000 { ; } }
            if n > 2 { big += 1; if shown < 20 { shown += 1; log("rx", n, &raw); } }
            } }
    }
    eprintln!("nreads={nreads} n2={n2} sizes={szs:?}");
    eprintln!("4 с: {bytes} байт ({:.0} кБ/с), {samples} отсчётов ({:.0} квыб/с), кадров {}, телеметрии {}, крупных {big}, версия {:?}",
        bytes as f64 / 4.0 / 1000.0, samples as f64 / 4.0 / 1000.0, st.frames_seen, st.telemetry_seen, st.info.as_ref().map(|i| i.version));
}
