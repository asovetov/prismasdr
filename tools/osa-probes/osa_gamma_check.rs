// Проверка разбора потока свипа и формулы Γ (осу103.rs) на захвате программы автора
// g11477.stripped: числа adc и |Γ| должны совпасть с эталонами эмулятора Osa103.exe.
#[path = "../src/osa103.rs"]
mod osa103;

fn main() {
    let path = std::env::args().nth(1).unwrap_or_else(|| "/tmp/osa-work/an/g11477.stripped".into());
    let data = std::fs::read(&path).expect("файл потока");
    let mut p = osa103::SweepParser::default();
    let mut g = osa103::GammaState::default();
    let mut di: i32 = -1;
    let mut data_frames = 0;
    let mut crc16 = osa103::crc16_modbus(b"123456789");
    println!("crc(123456789) = {:04x} (ждали 4b37)", crc16);
    crc16 = 0;
    let _ = crc16;
    for i in 1..=200 {
        let _ = i;
    }
    p.feed(&data, |fr| {
        if fr.kind == 0x0f {
            data_frames += 1;
            di += 1;
            let (p1, p3) = fr.payload.split_at(11000);
            g.push(p1, p3);
            if [1, 2, 10, 25, 51, 52, 53, 104, 127].contains(&di) {
                let mut gmax: f64 = 0.0;
                let mut sum = 0.0;
                let mut valid = 0usize;
                for k in 0..g.adc {
                    let m = (g.re[k] * g.re[k] + g.im[k] * g.im[k]).sqrt();
                    if m < 1e10 {
                        if m > gmax { gmax = m; }
                        sum += m;
                        valid += 1;
                    }
                }
                println!("кадр {di}: adc={} gmax={:.3e} gmean={:.3e}", g.adc, gmax, sum / valid.max(1) as f64);
            }
        }
    });
    println!("данных: {data_frames}, конфиг: {}, плохая CRC: {}", p.cfg_frames, p.bad_crc);
}
