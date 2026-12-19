// Полный цикл SDR и дамп первых пакетов данных в /tmp/sdr_dump.bin (сырые bulk-IN с 2 статусными байтами).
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
    osa.start_sdr(osa_sdr::FPGA_FW).expect("start_sdr");
    osa.write_raw(&[0xa5, 0x00, 0x00]).expect("a5");
    let mut raw = vec![0u8; 16384]; let mut st = osa_sdr::SampleStream::new();
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(3) && st.info.is_none() {
        if let Ok((n, _)) = osa.read_chunk(&mut raw, 100) { if n > 0 { st.push_packet(&raw[..n]); let _ = st.drain_samples(); } }
    }
    if st.info.is_none() { eprintln!("нет 5a 02"); return; }
    osa.send_body(&osa_sdr::pack(&osa_sdr::start_body())).expect("start");
    for slot in 0..8usize { std::thread::sleep(Duration::from_millis(1)); osa.send_body(&osa_sdr::table_body(slot)).expect("table"); }
    std::thread::sleep(Duration::from_millis(1));
    osa.set_freq_sdr(hz).expect("freq");
    let mut f = std::fs::File::create("/tmp/sdr_dump.bin").unwrap();
    let t = Instant::now(); let mut tot = 0usize; let mut cnt = 0;
    while t.elapsed() < Duration::from_secs(2) {
        if let Ok((n, _)) = osa.read_chunk(&mut raw, 100) { if n > 0 { use std::io::Write; let _ = f.write_all(&(n as u32).to_le_bytes()); let _ = f.write_all(&raw[..n]); tot += n; cnt += 1; } }
    }
    eprintln!("дамп: {tot} байт в {cnt} трансферах за 2 с");
}
