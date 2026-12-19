// Эксперимент: после заливки битстрима пробуем разные способы выйти из bitbang и поймать ответ на a5.
#[path = "../src/osa_sdr.rs"]
#[allow(dead_code)]
mod osa_sdr;
#[path = "../src/osa103.rs"]
#[allow(dead_code)]
mod osa103;
use std::time::{Duration, Instant};

fn main() {
    let variant = std::env::args().nth(1).unwrap_or_else(|| "dll".into());
    let osa = osa103::Osa::open_all().expect("open");
    osa.ftdi_prepare_openhw().expect("prep");
    // bitbang + upload (как DLL)
    osa.ctl_pub(0x0b, 0x0185);
    for (b, gap) in [(0x00u8, 10.0), (0x80, 20.0), (0x00, 15.0), (0x80, 50.0)] {
        osa.write_raw(&[b]).unwrap();
        osa103::sleep_pub(gap);
    }
    let mut buf = Vec::with_capacity(16384);
    for &byte in osa_sdr::FPGA_FW {
        for bit in (0..8).rev() {
            let v = (byte >> bit) & 1;
            buf.push(0x80 | v); buf.push(0x84 | v);
            if buf.len() == 16384 { osa.write_raw(&buf).unwrap(); buf.clear(); }
        }
    }
    if !buf.is_empty() { osa.write_raw(&buf).unwrap(); }
    let mut tail = Vec::new(); for _ in 0..64 { tail.push(0x85); tail.push(0x81); }
    osa.write_raw(&tail).unwrap();
    match variant.as_str() {
        "dll_sleep" => {
            osa103::sleep_pub(1.0);
            osa.ctl_pub(0x0b, 0x0105);
            osa.ctl_pub(0x0b, 0x0005);
            for _ in 0..6 { osa.ctl_pub(0x00, 0x0001); }
            osa.write_raw(&[0xa5, 0x00, 0x00]).unwrap();
            std::thread::sleep(Duration::from_millis(500));
            let mut raw = vec![0u8; 16384];
            let mut all = Vec::new();
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(1) { if let Ok((n, _)) = osa.read_chunk(&mut raw, 50) { if n > 0 { all.extend_from_slice(&raw[..n]); } } }
            eprintln!("dll_sleep: после a5 за 1.5с {} байт, содержит 5a02={}", all.len(), all.windows(6).any(|w| w == [0x00, 0x5a, 0x02] || w == [0xaa, 0x0f, 0x55, 0xaa, 0x0f, 0x55]));
            return;
        }
        "dll" => {
            osa103::sleep_pub(1.0);
            osa.ctl_pub(0x0b, 0x0105);
            osa.ctl_pub(0x0b, 0x0005);
            for _ in 0..6 { osa.ctl_pub(0x00, 0x0001); }
        }
        "no0105" => {
            for _ in 0..6 { osa.ctl_pub(0x00, 0x0001); }
        }
        "0105_nowait" => {
            osa.ctl_pub(0x0b, 0x0105);
            osa103::sleep_pub(0.2);
            osa.ctl_pub(0x0b, 0x0005);
        }
        "bit005" => {
            osa.ctl_pub(0x0b, 0x0005);
        }
        "rst0185_0005" => {
            osa.ctl_pub(0x0b, 0x0005);
            osa.ctl_pub(0x0b, 0x0001);
            osa.ctl_pub(0x0b, 0x0005);
        }
        _ => {}
    }
    // читаем 200 мс, чтобы увидеть спокойный фон
    let mut raw = vec![0u8; 8192];
    let t = Instant::now(); let mut tot = 0; let mut kinds = std::collections::BTreeMap::new();
    while t.elapsed() < Duration::from_millis(200) {
        if let Ok((n, _)) = osa.read_chunk(&mut raw, 10) { if n > 0 { tot += n; let k = if n >= 3 && (raw[0] == 0x11 || raw[0] == 0x31) { (n as u32, raw[2] as u32) } else { (n as u32, 0) }; *kinds.entry(k).or_insert(0u32) += 1; } }
    }
    eprintln!("variant {variant}: фон 200мс {tot} байт, kinds(размер,байт2) {:?}", kinds.iter().take(6).collect::<Vec<_>>());
    osa.write_raw(&[0xa5, 0x00, 0x00]).unwrap();
    let t = Instant::now(); let mut n268 = 0; let mut shown = 0; let mut st = osa_sdr::SampleStream::new();
    while t.elapsed() < Duration::from_secs(2) {
        if let Ok((n, _)) = osa.read_chunk(&mut raw, 50) { if n > 0 { if n != 2 && n != 4096 { n268 += 1; if shown < 3 { shown += 1; eprintln!("  [{n}] {:02x?}", &raw[..n.min(36)]); } } st.push_packet(&raw[..n]); let _ = st.drain_samples(); } }
    }
    eprintln!("variant {variant}: после a5: не-сингл пакетов {n268}, info={:?}", st.info.as_ref().map(|i| (i.version, i.flags)));
}
