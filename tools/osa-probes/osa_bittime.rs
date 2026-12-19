// Проверка скорости передатчика FTDI в режиме bitbang 0x85: время записи и доставки.
#[path = "../src/osa_sdr.rs"]
#[allow(dead_code)]
mod osa_sdr;
#[path = "../src/osa103.rs"]
#[allow(dead_code)]
mod osa103;
use std::time::Instant;

fn main() {
    let osa = osa103::Osa::open_all().expect("ОСА103 не найден");
    osa.ftdi_prepare_openhw().expect("подготовка FTDI");
    // переводим в bitbang 0x85
    osa.ctl_pub(0x0b, 0x0185);
    let buf = vec![0x80u8; 16384];
    let t = Instant::now();
    for _ in 0..10 { osa.write_raw(&buf).expect("write"); }
    eprintln!("10 × 16384 байт bitbang записаны за {:?}", t.elapsed());
}
