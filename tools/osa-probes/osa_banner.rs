// Проба: прибор в баннер-простое (после программы автора) — вывести FTDI из
// прежнего режима и запустить SDR-режим кадрами ExtIO, без 10-секундной заливки ПЛИС.
#[path = "../src/osa103.rs"]
mod osa103;
fn table_frame(addr: u8, slot: usize) -> Vec<u8> {
    let first: [u16; 8] = [0x0555, 0x0754, 0x0953, 0x0b52, 0, 0, 0x0157, 0x0356];
    let mut f = vec![0u8; 25];
    for i in 0..8 { f[i * 3] = 0xaa; f[i * 3 + 1] = 0x0f; f[i * 3 + 2] = 0x55; }
    f.extend_from_slice(&[0x05, 0x04, 0x01, 0x00, 0x04, 0x00, addr]);
    let mut arr = vec![0u8; 1024];
    if slot != 4 && slot != 5 {
        let start = first[slot] as u32;
        for i in 0..512 { let v = (start + i as u32) as u16; arr[i * 2] = v as u8; arr[i * 2 + 1] = (v >> 8) as u8; }
    }
    f.extend_from_slice(&arr);
    f
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let secs: f64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(3.0);
    let osa = osa103::Osa::open_all().expect("открыть");
    let (probe_ok, _) = (osa103::probe_stream_pub(&osa), ());
    eprintln!("поток есть: {probe_ok}");
    osa.leave_bitbang().expect("leave bitbang");
    std::thread::sleep(std::time::Duration::from_millis(500));
    let mut raw = vec![0u8; 4096];
    let mut n_tot = 0usize;
    let mut banners = 0usize;
    let t0 = std::time::Instant::now();
    while t0.elapsed().as_millis() < 1500 {
        if let Ok((n, to)) = osa.read_chunk(&mut raw, 100) {
            if !to { n_tot += n; if n == 267 || n == 266 { banners += 1; } }
        }
    }
    eprintln!("после выхода из bitbang: {n_tot} байт за 1.5 с, баннеров {banners}");
    // если баннер пришёл — 267 байт на пакет — шлём кадр запуска SDR
    if banners > 0 || std::env::var("OSA_FORCE").is_ok() {
        // как в захвате HDSDR: после a5 00 00 ExtIO ЖДЁТ ответный кадр 00 5a 02 (он приходит через ~80 мс)
        // и только потом шлёт 00 a2. Пробуем дождаться заголовка ответа.
        let mut acc = Vec::new();
        let mut saw_5a = false;
        {
            let mut idx = 0usize;
            let t = std::time::Instant::now();
            while t.elapsed().as_millis() < 2000 && !saw_5a {
                if let Ok((n, false)) = osa.read_chunk(&mut raw, 100) {
                    acc.extend_from_slice(&raw[..n]);
                    while idx + 5 <= acc.len() {
                        if acc[idx] == 0xaa && acc[idx+1] == 0x0f && acc[idx+2] == 0x55 { break; }
                        idx += 1;
                    }
                    if acc.windows(5).any(|w| w == [0x00, 0x5a, 0x02, 0x07, 0x06]) { saw_5a = true; }
                }
            }
        }
        eprintln!("ответ 00 5a 02 после a5 00 00: {saw_5a} (накоплено {} байт)", acc.len());
        osa.send_sdr_start().expect("sdr start");
        if std::env::var("OSA_TBL_FIRST").is_ok() {
            // таблицы следом за кадром запуска, потом частота
            for (slot, addr) in [0xc0u8, 0xc4, 0xc8, 0xcc, 0xd0, 0xd4, 0xd8, 0xdc].into_iter().enumerate() {
                let t = table_frame(addr, slot); osa.write_raw(&t[..25]).expect("marker"); osa.write_raw(&t[25..]).expect("table");
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
        osa.set_freq(100_000_000).expect("freq");
        if std::env::var("OSA_TABLES").is_ok() {
            for (slot, addr) in [0xc0u8, 0xc4, 0xc8, 0xcc, 0xd0, 0xd4, 0xd8, 0xdc].into_iter().enumerate() {
                let t = table_frame(addr, slot); osa.write_raw(&t[..25]).expect("marker"); osa.write_raw(&t[25..]).expect("table");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            eprintln!("таблицы отправлены");
        }
        eprintln!("кадр SDR и частота отправлены");
    }
    let mut strip = osa103::FtdiStrip::new();
    let mut clean = Vec::new();
    let mut tot = 0usize;
    let t1 = std::time::Instant::now();
    let mut last = t1;
    while t1.elapsed().as_secs_f64() < secs {
        match osa.read_chunk(&mut raw, 200) {
            Ok((n, false)) => { tot += n; strip.push(&raw[..n], &mut clean); last = std::time::Instant::now(); }
            Ok(_) => {}
            Err(e) => { eprintln!("ошибка: {e}"); break; }
        }
    }
    eprintln!("после запуска: сырых {tot} байт за {secs} с, полезных {}, тишина {} мс", clean.len(), last.elapsed().as_millis());
    if clean.len() > 64 {
        let sum: u64 = clean.iter().map(|&b| b as u64).sum();
        let mn = *clean.iter().min().unwrap();
        let mx = *clean.iter().max().unwrap();
        let mut hist = std::collections::HashMap::new();
        for &b in &clean { *hist.entry(b).or_insert(0usize) += 1; }
        let top: Vec<(u8, usize)> = { let mut v: Vec<_> = hist.into_iter().collect(); v.sort_by(|a, b| b.1.cmp(&a.1)); v.truncate(6); v };
        eprintln!("среднее {:.1}, min {mn}, max {mx}, топ значений {:?}", sum as f64 / clean.len() as f64, top);
        eprintln!("первые байты: {:02x?}", &clean[..64.min(clean.len())]);
        let rest = &clean[clean.len().saturating_sub(400)..]; eprintln!("хвост: {:02x?}", rest);
    }
}
