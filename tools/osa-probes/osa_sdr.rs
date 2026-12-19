// Проба ОСА103 в режиме SDR по протоколу ExtIO_Osa.dll 3.10 (см. src/osa_sdr.rs).
// Запуск из корня проекта: cargo run --release --example osa_sdr -- [hz] [seconds]
//
// Что делает:
//  1. открывает FT232R (0403:6001);
//  2. сбрасывает FTDI (ResetDevice) и ставит 3 Мбит/с, latency 2 (как OpenHW);
//  3. StartHW: bitbang 0x85 + битстрим ПЛИС из DLL + SetBitMode(05) + a5 00 00;
//  4. ждёт ответ 00 5a 02 … (96 байт), печатает версию ПЛИС;
//  5. шлёт стартовый кадр a2 (166 байт) + 8 таблиц 05 + частоту 4a (78 байт);
//  6. читает поток, считает байты/отсчёты, печатает статистику и пару отсчётов.

#[path = "../src/osa_sdr.rs"]
#[allow(dead_code)]
mod osa_sdr;
#[path = "../src/osa103.rs"]
#[allow(dead_code)]
mod osa103;

use std::time::{Duration, Instant};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let hz: u32 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(14_074_000);
    let secs: f64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(3.0);
    let mode = std::env::var("OSA_MODE").unwrap_or_default();
    eprintln!("ОСА103 SDR (ExtIO 3.10): {hz} Гц, {secs} с, режим '{mode}'");

    let osa = osa103::Osa::open_all().expect("ОСА103 не найден");
    osa.ftdi_prepare_openhw().expect("подготовка FTDI");
    eprintln!("FTDI готов: 3 Мбит/с, latency 2");

    let t0 = Instant::now();
    osa.start_sdr(osa_sdr::FPGA_FW).expect("StartHW");
    eprintln!(
        "StartHW: заливка {} байт завершена за {:.2} с",
        osa_sdr::FPGA_FW.len(),
        t0.elapsed().as_secs_f32()
    );

    let mut st = osa_sdr::SampleStream::new();
    let mut raw = vec![0u8; 4096];

    if mode == "second" {
        // Как DLL: a5 00 00, через 1.5 с ещё раз a5 00 00, затем сразу читаем.
        osa.write_raw(&[0xa5, 0x00, 0x00]).expect("a5");
        std::thread::sleep(Duration::from_millis(1500));
        osa.write_raw(&[0xa5, 0x00, 0x00]).expect("a5 #2");
        let t = Instant::now();
        let mut got = 0usize;
        while t.elapsed() < Duration::from_secs(3) {
            if let Ok((n, _)) = osa.read_chunk(&mut raw, 50) {
                if n > 0 {
                    got += n;
                    if got < 20000 {
                        eprintln!("  вт [{n}]: {:02x?}", &raw[..n.min(32)]);
                    }
                    st.push_packet(&raw[..n]);
                    let _ = st.drain_samples();
                }
            }
        }
        eprintln!(
            "второй a5: {got} байт, 5a02={:?}, frames={}",
            st.info.as_ref().map(|i| i.version),
            st.frames_seen
        );
        return;
    }

    if mode == "fifo171" {
        // Проверка длины FIFO: после a5 00 00 выдержать 0.7 мс и записать что угодно (кадр 4a),
        // посмотреть, не придёт ли 5a 02 (двусторонние данные).
        osa.write_raw(&[0xa5, 0x00, 0x00]).expect("a5");
        std::thread::sleep(Duration::from_micros(700));
        let frame = osa_sdr::pack(&osa_sdr::freq_body(hz));
        osa.write_raw(&frame).expect("freq");
        let t = Instant::now();
        let mut got = 0usize;
        while t.elapsed() < Duration::from_secs(3) {
            if let Ok((n, _)) = osa.read_chunk(&mut raw, 50) {
                if n > 0 {
                    got += n;
                    if got < 20000 {
                        eprintln!("  фв [{n}]: {:02x?}", &raw[..n.min(32)]);
                    }
                    st.push_packet(&raw[..n]);
                    let _ = st.drain_samples();
                }
            }
        }
        eprintln!(
            "fifo171: {got} байт, 5a02={:?}, frames={}",
            st.info.as_ref().map(|i| i.version),
            st.frames_seen
        );
        return;
    }

    if mode == "noa5" {
        // Просто слушаем без a5 00 00.
        let t = Instant::now();
        let mut got = 0usize;
        while t.elapsed() < Duration::from_secs(2) {
            if let Ok((n, _)) = osa.read_chunk(&mut raw, 50) {
                if n > 0 {
                    got += n;
                    if got < 4000 {
                        eprintln!("  лис [{n}]: {:02x?}", &raw[..n.min(32)]);
                    }
                }
            }
        }
        eprintln!("noa5: {got} байт");
        return;
    }

    osa.write_raw(&[0xa5, 0x00, 0x00]).expect("a5");
    let mut first = true;
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut got_info = None;
    while Instant::now() < deadline && got_info.is_none() {
        match osa.read_chunk(&mut raw, 200) {
            Ok((n, false)) if n > 0 => {
                if first {
                    first = false;
                    eprintln!("  первое чтение [{n}]: {:02x?}", &raw[..n.min(48)]);
                }
                st.push_packet(&raw[..n]);
                let _ = st.drain_samples();
                if let Some(info) = st.info.clone() {
                    got_info = Some(info);
                }
            }
            Ok(_) => {}
            Err(e) => {
                eprintln!("ошибка чтения: {e}");
                break;
            }
        }
    }
    let Some(info) = got_info else {
        eprintln!("ответ 5a 02 не пришёл; отсчётов {}, кадров {}", st.samples, st.frames_seen);
        eprintln!("буфер: {:02x?}", &st.buf[..st.buf.len().min(96)]);
        return;
    };
    eprintln!(
        "ответ 5a 02: версия ПЛИС 0x{:02x}, флаги 0x{:02x}; cal1={:02x?}",
        info.version,
        info.flags,
        &info.cal1[..16]
    );

    osa.send_body(&osa_sdr::pack(&osa_sdr::start_body())).expect("стартовый кадр");
    std::thread::sleep(Duration::from_millis(20));
    for slot in 0..8 {
        osa.send_body(&osa_sdr::pack(&osa_sdr::table_body(slot))).expect("таблица");
        std::thread::sleep(Duration::from_millis(20));
    }
    osa.set_freq_sdr(hz).expect("частота");
    eprintln!("кадры: a2, 8 таблиц, частота — пошли; читаем поток {secs} с");

    let t1 = Instant::now();
    let mut total = 0u64;
    let mut samples = 0u64;
    let mut buf_samples: Vec<i16> = Vec::new();
    let mut shown = 0;
    while t1.elapsed().as_secs_f64() < secs {
        match osa.read_chunk(&mut raw, 200) {
            Ok((n, false)) if n > 0 => {
                total += n as u64;
                if shown < 6 {
                    shown += 1;
                    eprintln!("  пост [{n}]: {:02x?}", &raw[..n.min(40)]);
                }
                st.push_packet(&raw[..n]);
                let s = st.drain_samples();
                samples += s.len() as u64;
                if buf_samples.len() < 64 {
                    buf_samples.extend_from_slice(&s[..s.len().min(64 - buf_samples.len())]);
                }
            }
            Ok(_) => {}
            Err(e) => {
                eprintln!("ошибка чтения: {e}");
                break;
            }
        }
    }
    eprintln!(
        "поток: {total} сырых байт за {:.2} с ({:.0} кБ/с), отсчётов {samples}, кадров-заголовков {}, телеметрии {}",
        t1.elapsed().as_secs_f64(),
        total as f64 / 1024.0 / t1.elapsed().as_secs_f64().max(1e-6),
        st.frames_seen,
        st.telemetry_seen
    );
    eprintln!("первые отсчёты: {:?}", &buf_samples[..buf_samples.len().min(32)]);
}
