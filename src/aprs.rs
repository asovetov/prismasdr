//! APRS: разбор AX.25 из звука 1200 бод (AFSK) и разбор кадра.
//!
//! Цепочка: звук 48 кГц → сравнение энергий на 1200 и 2200 Гц → NRZI →
//! поиск флага 0x7E → снятие битстаффинга → проверка CRC-16 → поля кадра.

/// Разобранный кадр APRS.
#[derive(Debug, Clone)]
pub struct AprsFrame {
    pub source: String,
    pub destination: String,
    pub path: Vec<String>,
    pub info: String,
}

impl AprsFrame {
    /// Строка в виде, привычном для APRS: позывной, маршрут, текст.
    pub fn header(&self) -> String {
        if self.path.is_empty() {
            format!("{}>{}", self.source, self.destination)
        } else {
            format!("{}>{},{}", self.source, self.destination, self.path.join(","))
        }
    }

    /// Координаты из поля данных, если это позиция.
    pub fn position(&self) -> Option<(f64, f64)> {
        parse_position(&self.info)
    }

}

/// Широта и долгота в формате APRS: 8 знаков, минуты с сотыми.
pub fn parse_position(info: &str) -> Option<(f64, f64)> {
    let bytes = info.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    // у позиции после первого знака идут 8 знаков широты и символ таблицы
    let lat_start = match bytes[0] {
        b'!' | b'=' | b'/' | b'@' => 1,
        _ => return None,
    };
    let lat_raw = &info[lat_start..lat_start + 8];
    let table = bytes.get(lat_start + 8).copied()?;
    if !(table.is_ascii_alphabetic() || table == b'/') {
        return None;
    }
    let lon_start = lat_start + 9;
    if info.len() < lon_start + 9 {
        return None;
    }
    let lon_raw = &info[lon_start..lon_start + 9];

    let lat = parse_coord(lat_raw, 2)?;
    let lon = parse_coord(lon_raw, 3)?;
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return None;
    }
    Some((lat, lon))
}

fn parse_coord(raw: &str, deg_digits: usize) -> Option<f64> {
    if raw.len() < deg_digits + 6 {
        return None;
    }
    let deg: f64 = raw[..deg_digits].parse().ok()?;
    let minutes: f64 = raw[deg_digits..deg_digits + 5].parse().ok()?;
    let hemi = raw.as_bytes()[deg_digits + 5] as char;
    let value = deg + minutes / 60.0;
    match hemi {
        'S' | 'W' => Some(-value),
        'N' | 'E' => Some(value),
        _ => None,
    }
}

/// CRC-16 в варианте X.25 (отражённый, старший бит вперёд не нужен).
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &b in data {
        crc ^= b as u16;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0x8408;
            } else {
                crc >>= 1;
            }
        }
    }
    crc ^ 0xFFFF
}

/// Разбор кадра: адреса, повторы, поле данных.
pub fn decode_frame(frame: &[u8]) -> Option<AprsFrame> {
    if frame.len() < 16 {
        return None;
    }
    // последние два байта — контрольная сумма
    let (body, fcs) = frame.split_at(frame.len() - 2);
    let want = u16::from_le_bytes([fcs[0], fcs[1]]);
    if crc16(body) != want {
        return None;
    }

    let mut calls = Vec::new();
    let mut i = 0;
    while i + 7 <= body.len() {
        let mut call = String::new();
        for k in 0..6 {
            let c = body[i + k] >> 1;
            if c == b' ' as u8 || c == 0 {
                break;
            }
            call.push(c as char);
        }
        let ssid = (body[i + 6] >> 1) & 0x0F;
        if ssid > 0 {
            call.push('-');
            call.push_str(&ssid.to_string());
        }
        let last = body[i + 6] & 1 == 1;
        calls.push(call);
        i += 7;
        if last {
            break;
        }
    }
    if calls.len() < 2 {
        return None;
    }
    // у кадра UI после адресов идут управляющий байт и идентификатор протокола
    let mut info_at = i;
    if body.get(i) == Some(&0x03) {
        info_at += 1;
        if body.get(i + 1) == Some(&0xF0) {
            info_at += 1;
        }
    }
    let info = String::from_utf8_lossy(&body[info_at.min(body.len())..]).trim().to_string();
    Some(AprsFrame {
        destination: calls[0].clone(),
        source: calls[1].clone(),
        path: calls[2..].to_vec(),
        info,
    })
}

/// Демодулятор AFSK 1200 бод (Bell 202: 1200 и 2200 Гц).
///
/// Четыре перемножителя считают энергию обоих тонов; решение принимается
/// посередине бита после настоящей границы тона. Граница — момент смены
/// тона, а не счётчик: на длинной серии единиц смены нет вовсе, и любой
/// счётчик от смены на ней сбивается. Если смены нет дольше бита, граница
/// ставится по счётчику (ровно через `samples_per_bit`), а не по шуму.
pub struct AprsDemod {
    bits: Vec<u8>,
    /// индекс бита, где начинается собранный кадр
    frame_start: Option<usize>,
    rate: f32,
    samples_per_bit: usize,
    /// фазы тон-генераторов 1200 и 2200 Гц
    phase1200: f32,
    phase2200: f32,
    /// квадратуры обоих тонов после ФНЧ
    i1200: f32,
    q1200: f32,
    i2200: f32,
    q2200: f32,
    /// отсчётов с начала бита
    clock: usize,
    /// последний устойчивый знак разности энергий (0 — тона ещё не было)
    last_sign: i8,
    /// тон предыдущего переданного бита — для NRZI
    prev_tone: Option<bool>,
}

impl AprsDemod {
    pub fn new(rate: f32) -> Self {
        Self {
            bits: Vec::new(),
            frame_start: None,
            rate,
            samples_per_bit: (rate / 1200.0).round().max(2.0) as usize,
            phase1200: 0.0,
            phase2200: 0.0,
            i1200: 0.0,
            q1200: 0.0,
            i2200: 0.0,
            q2200: 0.0,
            clock: 0,
            last_sign: 0,
            prev_tone: None,
        }
    }

    pub fn process(&mut self, audio: &[f32], out: &mut Vec<AprsFrame>) {
        let tau = std::f32::consts::TAU;
        let d1200 = tau * 1200.0 / self.rate;
        let d2200 = tau * 2200.0 / self.rate;
        // ФНЧ после перемножителей: срез около 900 Гц
        let k = (1.0 - (-tau * 900.0 / self.rate).exp()).min(0.9);
        let n = self.samples_per_bit;
        let half = n / 2;

        for &s in audio {
            let (c1, s1) = self.phase1200.sin_cos();
            let (c2, s2) = self.phase2200.sin_cos();
            self.i1200 += (s * c1 - self.i1200) * k;
            self.q1200 += (s * s1 - self.q1200) * k;
            self.i2200 += (s * c2 - self.i2200) * k;
            self.q2200 += (s * s2 - self.q2200) * k;
            self.phase1200 += d1200;
            if self.phase1200 >= tau {
                self.phase1200 -= tau;
            }
            self.phase2200 += d2200;
            if self.phase2200 >= tau {
                self.phase2200 -= tau;
            }

            let e1 = self.i1200 * self.i1200 + self.q1200 * self.q1200;
            let e2 = self.i2200 * self.i2200 + self.q2200 * self.q2200;
            let diff = e1 - e2;
            let tone = diff > 0.0; // true — 1200 Гц
            // гистерезис: слабый шум около нуля не должен рвать такт
            let sign: i8 = if diff > 0.02 {
                1
            } else if diff < -0.02 {
                -1
            } else {
                0
            };

            if self.last_sign == 0 {
                // ждём первый устойчивый тон после тишины
                if sign != 0 {
                    self.last_sign = sign;
                    self.clock = 0;
                }
                continue;
            }

            // смена тона — настоящая граница бита: отсчёт начинается заново
            if sign != 0 && sign != self.last_sign {
                self.last_sign = sign;
                self.clock = 0;
                continue;
            }

            self.clock += 1;
            if self.clock == half {
                // середина бита: здесь тон устойчив, решаем
                self.push_tone(tone, out);
            }
            if self.clock >= n {
                self.clock = 0;
            }
        }
    }

    /// NRZI: смена тона — ноль, повтор — единица.
    fn push_tone(&mut self, tone_high: bool, out: &mut Vec<AprsFrame>) {
        if let Some(prev) = self.prev_tone {
            let bit = if tone_high == prev { 1 } else { 0 };
            self.bits.push(bit);
            self.on_bit(out);
        }
        self.prev_tone = Some(tone_high);
    }

    fn on_bit(&mut self, out: &mut Vec<AprsFrame>) {
        let len = self.bits.len();
        if len < 8 {
            return;
        }
        let window: u8 = self.bits[len - 8..]
            .iter()
            .fold(0u8, |a, &b| (a << 1) | b);
        if window != 0x7E {
            return;
        }

        // нашли флаг: содержимое между прошлым флагом и этим — кадр
        if let Some(start) = self.frame_start {
            let from = start + 8;
            let to = len - 8;
            if to > from + 8 {
                if let Some(bytes) = unstuff(&self.bits[from..to]) {
                    if let Some(frame) = decode_frame(&bytes) {
                        out.push(frame);
                    }
                }
            }
        }
        self.frame_start = Some(len - 8);

        // держим буфер коротким: старое не нужно
        if len > 8192 {
            if let Some(start) = self.frame_start {
                self.bits.drain(..start);
                self.frame_start = Some(0);
            }
        }
    }
}

/// Снимает вставленные нули после пяти единиц подряд и собирает байты.
/// AX.25 передаёт биты младшим вперёд.
fn unstuff(bits: &[u8]) -> Option<Vec<u8>> {
    let mut clean = Vec::with_capacity(bits.len());
    let mut ones = 0;
    for &b in bits {
        if ones == 5 {
            if b != 0 {
                return None;
            }
            ones = 0;
            continue;
        }
        clean.push(b);
        if b == 1 {
            ones += 1;
        } else {
            ones = 0;
        }
    }
    if clean.len() % 8 != 0 || clean.is_empty() {
        return None;
    }
    let mut bytes = Vec::with_capacity(clean.len() / 8);
    for chunk in clean.chunks(8) {
        let mut v = 0u8;
        for (k, &b) in chunk.iter().enumerate() {
            v |= b << k;
        }
        bytes.push(v);
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    /// Живая проверка на звуке от чужого модулятора: direwolf пишет wav,
    /// мы разбираем. Пока не проходит: наш демодулятор не разбирает чужую
    /// модуляцию, такт сбивается на длинных сериях. Файл делается так:
    ///   printf 'R1ABC>APRS,WIDE1-1:!5955.00N/03020.00E-Test\n' > /tmp/pkt.txt
    ///   gen_packets -r 48000 -a 80 -o /tmp/aprs-test.wav /tmp/pkt.txt
    #[test]
    fn decodes_wav_from_direwolf() {
        let Ok(raw) = std::fs::read("/tmp/aprs-test.wav") else {
            eprintln!("wav от direwolf нет, тест пропущен");
            return;
        };
        // 44 байта заголовка риффа, дальше 16 бит моно
        let pcm: Vec<f32> = raw[44..]
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0)
            .collect();
        let mut demod = AprsDemod::new(48_000.0);
        let mut got = Vec::new();
        demod.process(&pcm, &mut got);
        let joined: String = got.iter().map(|f| f.info.clone()).collect();
        assert!(
            joined.contains("Test"),
            "не разобрали пакет от direwolf: {joined:?}"
        );
        assert_eq!(got[0].source, "R1ABC");
    }

    use super::*;

    /// Собирает кадр AX.25 в байты: адреса, данные, контрольная сумма.
    fn build_frame(src: &str, dst: &str, info: &str) -> Vec<u8> {
        fn addr(call: &str, ssid: u8, last: bool) -> Vec<u8> {
            let mut out = vec![];
            let mut name = call.to_string();
            name.push_str(&" ".repeat(6usize.saturating_sub(name.len())));
            for c in name.bytes().take(6) {
                out.push(c << 1);
            }
            out.push(0x60 | (ssid << 1) | if last { 1 } else { 0 });
            out
        }
        let mut body = Vec::new();
        body.extend(addr(dst, 0, false));
        body.extend(addr(src, 9, true));
        body.push(0x03);
        body.push(0xF0);
        body.extend(info.bytes());
        let fcs = crc16(&body);
        body.extend_from_slice(&fcs.to_le_bytes());
        body
    }

    /// Кодирует байты в биты: флаг, битстаффинг, флаг, затем AFSK.
    fn modulate(bytes: &[u8], rate: f32) -> Vec<f32> {
        let mut bits = Vec::new();
        let flag = [0, 1, 1, 1, 1, 1, 1, 0];
        // как в эфире: перед кадром идут повторные флаги, иначе приёмник
        // не успевает поймать начало
        for _ in 0..8 {
            bits.extend_from_slice(&flag);
        }
        let mut ones = 0;
        for &b in bytes {
            // AX.25 передаёт байт младшим битом вперёд
            for k in 0..8 {
                let bit = (b >> k) & 1;
                bits.push(bit);
                if bit == 1 {
                    ones += 1;
                    if ones == 5 {
                        bits.push(0);
                        ones = 0;
                    }
                } else {
                    ones = 0;
                }
            }
        }
        bits.extend_from_slice(&flag);

        // NRZI: единица — без смены, ноль — смена тона
        let mut audio = Vec::new();
        let mut tone: f32 = 1200.0;
        let spb = rate / 1200.0;
        for bit in bits {
            if bit == 0 {
                tone = if tone == 1200.0 { 2200.0 } else { 1200.0 };
            }
            let n = spb as usize;
            for k in 0..n {
                let t = k as f32 / rate;
                audio.push((std::f32::consts::TAU * tone * t).sin() * 0.8);
            }
        }
        audio
    }

    #[test]
    fn decodes_position_packet_from_audio() {
        let info = "!5956.32N/03018.65E>Привет из Петербурга";
        let bytes = build_frame("R1ABC", "APRS", info);
        let audio = modulate(&bytes, 48_000.0);

        let mut demod = AprsDemod::new(48_000.0);
        let mut frames = Vec::new();
        demod.process(&audio, &mut frames);

        assert!(!frames.is_empty(), "кадр не разобран");
        let f = &frames[0];
        assert_eq!(f.source, "R1ABC-9");
        assert_eq!(f.info, info);
        let (lat, lon) = f.position().expect("координаты не найдены");
        assert!((lat - 59.9386).abs() < 0.01, "широта {lat}");
        assert!((lon - 30.3108).abs() < 0.01, "долгота {lon}");
    }

    #[test]
    fn rejects_broken_frame() {
        let mut bytes = build_frame("R1ABC", "APRS", "!5956.32N/03018.65E>");
        bytes[10] ^= 0x01;
        assert!(decode_frame(&bytes).is_none(), "битый кадр принят");
    }

    #[test]
    fn parses_coordinates_only_once() {
        let f = AprsFrame {
            source: "X".into(),
            destination: "APRS".into(),
            path: vec![],
            info: "!5956.32N/03018.65E>текст".into(),
        };
        assert!(f.position().is_some());
        let f2 = AprsFrame {
            source: "X".into(),
            destination: "APRS".into(),
            path: vec![],
            info: ">просто статус".into(),
        };
        assert!(f2.position().is_none());
    }
}
