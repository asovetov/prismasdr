// Проба: полный цикл SDR (ExtIO 3.10) на железе, ищем причину нестабильного ответа на a5.
#[path = "../src/osa_sdr.rs"]
#[allow(dead_code)]
mod osa_sdr;
#[path = "../src/osa103.rs"]
#[allow(dead_code)]
mod osa103;
use std::time::{Duration, Instant};

fn main() {
    let osa = osa103::Osa::open_all().expect("ОСА103 не найден");
    osa.ftdi_prepare_openhw().expect("подготовка FTDI");
    if let Ok(v) = std::env::var("CLOSEDEV") { if v == "1" { osa.ctl_pub(0x00, 0x0000); std::thread::sleep(Duration::from_millis(3)); } }
    let gap_before_reset = std::env::var("GAP_MS").ok().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    if gap_before_reset > 0 { std::thread::sleep(Duration::from_millis(gap_before_reset)); }
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop2 = stop.clone();
    let reader = if std::env::var("CONC_READ").is_ok() {
        let o2 = osa.dup();
        Some(std::thread::spawn(move || {
            let mut b = vec![0u8; 4096]; let mut tot = 0usize; let mut kinds = std::collections::HashMap::new();
            while !stop2.load(std::sync::atomic::Ordering::Relaxed) {
                if let Ok((n, _)) = o2.read_chunk(&mut b, 1) { if n > 0 { tot += n; if n >= 2 { *kinds.entry((b[0], b[1], b[2])).or_insert(0) += 1; } } }
            }
            (tot, kinds)
        }))
    } else { None };
    let t0 = Instant::now();
    // как DLL: 0b 0185 -> 00/80/00/80 с паузами 10/20/15/50 мс -> заливка -> 64 пары 85 81 -> 1 мс -> 0105 -> 0005
    if std::env::var("RESET_FIRST").is_ok() { osa.ctl_pub(0x00, 0x0000); std::thread::sleep(Duration::from_millis(3)); }
    osa.ctl_pub(0x0b, 0x0185);
    let t_bm = Instant::now();
    let gaps: [(u8, f64); 4] = match std::env::var("GAPS").as_deref() {
        Ok("long") => [(0x00, 20.0), (0x80, 40.0), (0x00, 30.0), (0x80, 100.0)],
        Ok("short") => [(0x00, 5.0), (0x80, 10.0), (0x00, 7.0), (0x80, 25.0)],
        Ok("hdsdr") => [(0x00, 14.0), (0x80, 31.6), (0x00, 31.0), (0x80, 63.0)],
        _ => [(0x00, 10.0), (0x80, 20.0), (0x00, 15.0), (0x80, 50.0)],
    };
    for (b, gap) in gaps {
        osa.write_raw(&[b]).expect("bb");
        osa103::sleep_pub(gap);
    }
    eprintln!("после 0b0185 до заливки: {:?}", t_bm.elapsed());
    let mut buf = Vec::with_capacity(16384);
    for &byte in osa_sdr::FPGA_FW {
        for bit in (0..8).rev() {
            let v = (byte >> bit) & 1;
            buf.push(0x80 | v);
            buf.push(0x84 | v);
            if buf.len() == 16384 { osa.write_raw(&buf).expect("fw"); buf.clear();
                if let Ok(v) = std::env::var("PACE_US") { if let Ok(u) = v.parse::<u64>() { if u > 0 { std::thread::sleep(Duration::from_micros(u)); } } }
            }
        }
    }
    if !buf.is_empty() { osa.write_raw(&buf).expect("fw"); }
    let mut tail = Vec::with_capacity(128);
    for _ in 0..64 { tail.push(0x85); tail.push(0x81); }
    osa.write_raw(&tail).expect("tail");
    osa103::sleep_pub(1.0);
    osa.ctl_pub(0x0b, 0x0105);
    osa.ctl_pub(0x0b, 0x0005);
    let np: usize = std::env::var("NPURGE").ok().and_then(|s| s.parse().ok()).unwrap_or(6);
    for _ in 0..np { osa.ctl_pub(0x00, 0x0001); }
    eprintln!("заливка+переключение: {:?}", t0.elapsed());
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    if let Some(r) = reader { let (tot, kinds) = r.join().unwrap(); eprintln!("reader: {tot} байт, kinds {:?}", kinds.iter().take(8).collect::<Vec<_>>()); }
    osa.write_raw(&[0xa5, 0x00, 0x00]).expect("a5");
    // после a5: как в захвате, на хосте пошло 1.5 мс задержка + кадр 0x04 (01 00 00 00 00 00)? нет — пропустим
    if std::env::var("POLL_THREAD").is_ok() {
        // DLL: после a5 сразу в том же потоке 0xc8 раз: GetQueueStatus, Read (64к), 5 мс
        std::thread::sleep(Duration::from_millis(5));
        let mut raw2 = vec![0u8; 4096];
        let t = Instant::now();
        let mut tot = 0;
        while t.elapsed() < Duration::from_millis(2000) {
            if let Ok((n, _)) = osa.read_chunk(&mut raw2, 5) { tot += n; }
        }
        eprintln!("poll thread: {tot} байт");
    }
    let mut raw = vec![0u8; 8192];
    let mut st = osa_sdr::SampleStream::new();
    let t = Instant::now();
    let mut shown = 0; let mut tot = 0usize;
    while t.elapsed() < Duration::from_secs(3) && st.info.is_none() {
        if let Ok((n, _)) = osa.read_chunk(&mut raw, 100) {
            if n > 0 {
                tot += n;
                if n != 2 && shown < 8 { shown += 1; eprintln!("  [{n}] @{:?}: {:02x?}", t.elapsed(), &raw[..n.min(40)]); }
                if std::env::var("DBG").is_ok() { let _ = std::fs::OpenOptions::new().create(true).append(true).open("/tmp/after.bin").map(|mut f| { use std::io::Write; let _ = f.write_all(&raw[..n]); }); }
                let _ = std::fs::OpenOptions::new().create(true).append(true).open("/tmp/dump_after_a5.bin").map(|mut f| { use std::io::Write; let _ = f.write_all(&raw[..n]); });
                st.push_packet(&raw[..n]);
                let _ = st.drain_samples();
            }
        }
    }
    eprintln!("итог: {tot} байт, info={:?} за {:?}", st.info.as_ref().map(|i| (i.version, i.flags)), t.elapsed());
    if st.info.is_none() && std::env::var("REA5").is_ok() {
        for k in 0..5 {
            std::thread::sleep(Duration::from_millis(1000));
            osa.write_raw(&[0xa5, 0x00, 0x00]).expect("a5 retry");
            let t = Instant::now();
            let mut tot = 0usize;
            while t.elapsed() < Duration::from_millis(800) && st.info.is_none() {
                if let Ok((n, _)) = osa.read_chunk(&mut raw, 50) { if n > 0 { tot += n; st.push_packet(&raw[..n]); let _ = st.drain_samples(); } }
            }
            eprintln!("retry #{k}: {tot} байт info={:?}", st.info.as_ref().map(|i| (i.version, i.flags)));
            if st.info.is_some() { break; }
        }
    }
}
