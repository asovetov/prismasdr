// Эксперимент: битстрим длиной 5227e (как DLL) vs полный блок 5397440 байт из data/osa103-sdr-init.bin (старый AA-блок).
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
    osa.write_raw(&[0xa5, 0x00, 0x00]).expect("a5");
    let mut raw = vec![0u8; 16384];
    let mut st = osa_sdr::SampleStream::new();
    let t = Instant::now();
    let mut tot = 0; let mut shown = 0;
    while t.elapsed() < Duration::from_secs(3) && st.info.is_none() {
        if let Ok((n, _)) = osa.read_chunk(&mut raw, 100) { if n > 0 { tot += n; st.push_packet(&raw[..n]); let _ = st.drain_samples(); if n > 2 && shown < 3 { shown += 1; eprintln!("  [{n}] {:02x?}", &raw[..n.min(36)]); } } }
    }
    eprintln!("итог1: {tot}, info={:?}", st.info.as_ref().map(|i| (i.version, i.flags)));
    // если не ответил — попробуем ещё раз полный цикл, но теперь сначала ResetDevice
    if st.info.is_none() {
        osa.ctl_pub(0x00, 0x0000);
        std::thread::sleep(Duration::from_millis(5));
        osa.ftdi_prepare_openhw().expect("prep2");
        osa.start_sdr_raw(osa_sdr::FPGA_FW, 6).expect("start2");
        osa.write_raw(&[0xa5, 0x00, 0x00]).expect("a5b");
        let t = Instant::now(); let mut tot = 0; let mut shown = 0;
        while t.elapsed() < Duration::from_secs(3) && st.info.is_none() {
            if let Ok((n, _)) = osa.read_chunk(&mut raw, 100) { if n > 0 { tot += n; st.push_packet(&raw[..n]); let _ = st.drain_samples(); if n > 2 && shown < 3 { shown += 1; eprintln!("  2[{n}] {:02x?}", &raw[..n.min(36)]); } } }
        }
        eprintln!("итог2: {tot}, info={:?}", st.info.as_ref().map(|i| (i.version, i.flags)));
    }
}
