// Эксперимент: после заливки ПЛИС и выхода из bitbang — сразу шлём a5 и читаем 10 с, печатаем всё, что не 2-байтный статус.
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
    osa.start_sdr_raw(osa_sdr::FPGA_FW, 6).expect("start");
    eprintln!("start за {:?}", t0.elapsed());
    osa.write_raw(&[0xa5, 0x00, 0x00]).expect("a5");
    let mut raw = vec![0u8; 16384];
    let t = Instant::now();
    let mut n2 = 0u32; let mut big = 0usize; let mut shown = 0;
    while t.elapsed() < Duration::from_secs(10) {
        if let Ok((n, _)) = osa.read_chunk(&mut raw, 100) {
            if n == 2 { n2 += 1; } else if n > 0 { big += n; if shown < 20 { shown += 1; eprintln!("{:?} [{n}]: {:02x?}", t.elapsed(), &raw[..n.min(48)]); } }
        }
    }
    eprintln!("10 с: n2={n2} big={big}");
}
