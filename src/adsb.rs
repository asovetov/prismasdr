//! Приём и разбор сообщений ADS-B (1090 МГц).
//!
//! Цепочка: огибающая IQ → пересчёт к 2 Мвыб/с → поиск преамбулы → срез битов →
//! проверка чётности → разбор DF17/DF18 (позывной, высота, скорость, координаты).
//! Координаты восстанавливаются по паре сообщений «чёт/нечет» (CPR).

use std::f64::consts::PI;

const CRC_POLY: u32 = 0xFFF409;

/// Одно принятое сообщение.
#[derive(Debug, Clone)]
pub struct AdsbMessage {
    pub icao: u32,
    pub payload: Vec<u8>,
}

impl AdsbMessage {
    /// Позывной из сообщений опознавания (типы 1–4).
    pub fn callsign(&self) -> Option<String> {
        // тип плюс шесть байт знаков
        if self.payload.len() < 7 {
            return None;
        }
        let tc = self.payload[0] >> 3;
        if !(1..=4).contains(&tc) {
            return None;
        }
        const CHARS: &[u8] = b"#ABCDEFGHIJKLMNOPQRSTUVWXYZ#####_###############0123456789######";
        // шесть байт после типа — восемь знаков по шесть бит
        let mut acc: u64 = 0;
        for b in &self.payload[1..7] {
            acc = (acc << 8) | *b as u64;
        }
        let mut out = String::new();
        for i in 0..8 {
            let idx = ((acc >> (42 - i * 6)) & 0x3F) as usize;
            let c = CHARS.get(idx).copied().unwrap_or(b'_');
            out.push(if c == b'_' { ' ' } else { c as char });
        }
        let trimmed = out.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    }

    /// Высота в футах (типы 9–18, воздушные).
    pub fn altitude(&self) -> Option<i32> {
        if self.payload.len() < 8 {
            return None;
        }
        let tc = self.payload[0] >> 3;
        if !(9..=18).contains(&tc) {
            return None;
        }
        let bits = ((self.payload[2] as u32) << 4) | ((self.payload[3] as u32) >> 4);
        const Q: u32 = 0x10;
        if bits & Q != 0 {
            let n = ((bits & 0x1F80) >> 2) | (bits & 0x3F);
            Some(n as i32 * 25 - 1000)
        } else {
            None
        }
    }

    /// Скорость и курс из сообщений о движении (тип 19).
    pub fn velocity(&self) -> Option<(f64, f64)> {
        if self.payload.len() < 11 {
            return None;
        }
        let tc = self.payload[0] >> 3;
        if tc != 19 {
            return None;
        }
        let subtype = self.payload[0] & 0x07;
        if subtype < 1 || subtype > 2 {
            return None;
        }
        let moving = ((self.payload[1] as u32 & 0x07) << 8) | self.payload[2] as u32;
        if moving == 0 {
            return None;
        }
        let speed = (moving - 1) as f64 * if subtype == 2 { 4.0 } else { 1.0 };

        let heading_raw = ((self.payload[3] as u32 & 0x03) << 8) | self.payload[4] as u32;
        if heading_raw == 0 {
            return None;
        }
        Some((speed, heading_raw as f64 * 360.0 / 1024.0))
    }

    /// Пара для восстановления координат: чёт/нечет.
    pub fn cpr(&self) -> Option<Cpr> {
        if self.payload.len() < 11 {
            return None;
        }
        let tc = self.payload[0] >> 3;
        if !((5..=18).contains(&tc) || (20..=22).contains(&tc)) {
            return None;
        }
        if tc == 19 {
            return None;
        }
        let odd = (self.payload[2] & 0x04) != 0;
        let lat = ((self.payload[2] as u32 & 0x03) << 15)
            | ((self.payload[3] as u32) << 7)
            | ((self.payload[4] as u32) >> 1);
        let lon = ((self.payload[4] as u32 & 0x01) << 16)
            | ((self.payload[5] as u32) << 8)
            | self.payload[6] as u32;
        Some(Cpr {
            odd,
            lat: lat as f64 / 131072.0,
            lon: lon as f64 / 131072.0,
            surface: tc >= 20,
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Cpr {
    pub odd: bool,
    pub lat: f64,
    pub lon: f64,
    pub surface: bool,
}

/// Восстановление координат по паре сообщений (глобально однозначно).
pub fn cpr_global(even: &Cpr, odd: &Cpr) -> Option<(f64, f64)> {
    if even.odd == odd.odd || even.surface != odd.surface {
        return None;
    }
    let (lat_e, lat_o) = (even.lat, odd.lat);
    let (lon_e, lon_o) = (even.lon, odd.lon);

    let j = (59.0 * lat_e - 60.0 * lat_o + 0.5).floor();
    // доля зоны прибавляется ДО умножения на размер зоны
    let mut lat_even = 6.0 * ((j % 60.0) + lat_e);
    let mut lat_odd = 360.0 / 59.0 * ((j % 59.0) + lat_o);
    if lat_even >= 270.0 {
        lat_even -= 360.0;
    }
    if lat_odd >= 270.0 {
        lat_odd -= 360.0;
    }

    if !(-90.0..=90.0).contains(&lat_even) || !(-90.0..=90.0).contains(&lat_odd) {
        return None;
    }

    let n_even = nl(lat_even);
    let n_odd = nl(lat_odd);
    if n_even != n_odd {
        return None;
    }

    let m = (lon_e * (n_even - 1.0) - lon_o * n_even + 0.5).floor();
    let lon = 360.0 / n_even * ((m % n_even) + lon_e);

    let lat = if even.odd {
        lat_odd
    } else {
        lat_even
    };
    let lon = if lon > 180.0 { lon - 360.0 } else { lon };
    Some((lat, lon))
}

/// Число долготных зон по широте — по формуле из спецификации.
fn nl(lat: f64) -> f64 {
    let lat = lat.abs();
    if lat >= 87.0 {
        return 2.0;
    }
    let nz = 15.0;
    let a = 1.0 - (PI / (2.0 * nz)).cos();
    let b = (PI * lat / 180.0).cos().powi(2);
    let x = (1.0 - a / b).clamp(-1.0, 1.0);
    (2.0 * PI / x.acos()).floor().max(2.0)
}

/// Демодулятор: ищет преамбулы и срезает биты.
pub struct Demodulator {
    iq16: bool,
    mag: Vec<f32>,
    noise: f32,
    /// счётчики для проверки: найдено преамбул, прошло чётность, распознано
    pub preambles: u64,
    pub crc_ok: u64,
    pub df17: u64,
    /// последняя оценка шумового пола и среднего уровня потока — для журнала
    pub last_noise: f32,
    pub last_mean: f32,
    even: Option<(Cpr, std::time::Instant)>,
    odd: Option<(Cpr, std::time::Instant)>,
}

impl Demodulator {
    pub fn new() -> Self {
        Self {
            iq16: false,
            mag: Vec::with_capacity(4096),
            noise: 1.0,
            preambles: 0,
            crc_ok: 0,
            df17: 0,
            last_noise: 0.0,
            last_mean: 0.0,
            even: None,
            odd: None,
        }
    }

    /// Входная квадратура 16-битная i16 LE (ОСА103), а не 8-битная (RTL-SDR).
    pub fn set_iq16(&mut self, iq16: bool) {
        self.iq16 = iq16;
    }

    /// Родная частота приёма: пересчёт к 2 Мвыб/с размывал импульсы и ломал преамбулу.
    pub fn process(
        &mut self,
        iq: &[u8],
        rate: f64,
        out: &mut Vec<AdsbMessage>,
        fix: &mut Option<(u32, f64, f64)>,
    ) {
        self.mag.clear();
        // 8-битная квадратура RTL-SDR (смещение 127,5) или 16-битная i16 LE
        // ОСА103; вторая приводится к шкале первой (1/256), пороги одни на обеих.
        // Ширину задаёт приёмник (`set_iq16`), а не длина буфера: у 8-битного
        // потока (2 байта на пару) длина тоже бывает нечётной.
        let iq16 = self.iq16;
        let k = 1.0 / 256.0;
        if iq16 {
            for p in iq.chunks_exact(4) {
                let i = i16::from_le_bytes([p[0], p[1]]) as f32 * k;
                let q = i16::from_le_bytes([p[2], p[3]]) as f32 * k;
                self.mag.push((i * i + q * q).sqrt());
            }
        } else {
            for pair in iq.chunks_exact(2) {
                let i = pair[0] as f32 - 127.5;
                let q = pair[1] as f32 - 127.5;
                self.mag.push((i * i + q * q).sqrt());
            }
        }
        if self.mag.len() < 128 {
            return;
        }

        // шумовой пол — медиана блока, она не боится одиночных выбросов
        let mut sample: Vec<f32> = self.mag.iter().step_by(7).copied().collect();
        sample.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let median = sample[sample.len() / 2];
        // медиана блока и есть шумовой пол: сглаживание только мешало —
        // на первом блоке оценка была занижена и преамбула не проходила
        self.noise = median;
        let (mut sum_i, mut sum_q) = (0.0f32, 0.0f32);
        if iq16 {
            for p in iq.chunks_exact(4) {
                sum_i += i16::from_le_bytes([p[0], p[1]]) as f32 * k;
                sum_q += i16::from_le_bytes([p[2], p[3]]) as f32 * k;
            }
        } else {
            for pair in iq.chunks_exact(2) {
                sum_i += pair[0] as f32 - 127.5;
                sum_q += pair[1] as f32 - 127.5;
            }
        }
        let npairs = (self.mag.len()).max(1) as f32;
        self.last_mean = (sum_i + sum_q) / (2.0 * npairs);
        self.last_noise = median;

        let high = (self.noise * 2.0).max(2.0);
        let mid = (self.noise * 1.35).max(1.6);
        let us = rate / 1e6; // отсчётов в микросекунде

        let at = |pos: f64| -> f32 {
            let i = pos as usize;
            if i + 1 >= self.mag.len() {
                0.0
            } else {
                self.mag[i]
            }
        };
        // максимум в окне ±tol вокруг точки — терпим к дрожанию фазы
        let peak = |pos: f64, tol: f64| -> f32 {
            let len = self.mag.len();
            if len == 0 {
                return 0.0;
            }
            let lo = ((pos - tol).max(0.0) as usize).min(len - 1);
            let hi = (((pos + tol) as usize).min(len - 1)).max(lo);
            let mut m = 0.0f32;
            for k in lo..=hi {
                if self.mag[k] > m {
                    m = self.mag[k];
                }
            }
            m
        };

        let mut i = 0usize;
        // кадр: 8 мкс преамбулы и 112 бит по 1 мкс, всего 120 мкс
        let need = ((8.0 + 112.0) * us) as usize;
        while i + need <= self.mag.len() {
            let base = i as f64;

            // преамбула: импульсы на 0, 1, 3.5 и 4.5 мкс
            let p0 = peak(base, 0.4 * us);
            let p1 = peak(base + 1.0 * us, 0.35 * us);
            let p2 = peak(base + 3.5 * us, 0.35 * us);
            let p3 = peak(base + 4.5 * us, 0.35 * us);
            // Проверяем только широкие промежутки: между 3,5 и 4,5 мкс окно
            // всего в микросекунду, и при дрожании фазы туда попадает сам импульс
            let g0 = peak(base + 2.25 * us, 0.3 * us);
            let g_end = peak(base + 5.5 * us, 0.3 * us);

            let ok = p0 > high
                && p1 > high
                && p2 > mid
                && p3 > mid
                && g0 < high
                && g_end < high;

            if !ok {
                i += 1;
                continue;
            }
            self.preambles += 1;

            let start = base + 8.0 * us;
            let mut bits = [0u8; 14];
            // Бит решается сравнением энергии половин: импульс в начале бита —
            // единица, в середине — ноль. Поиск максимума срабатывал хуже:
            // при 2,4 Мвыб/с импульс занимает чуть больше одного отсчёта.
            let energy = |from: f64, to: f64| -> f32 {
                let a = from.round().max(0.0) as usize;
                let b = (to.round() as usize).min(self.mag.len());
                if b <= a {
                    return 0.0;
                }
                self.mag[a..b].iter().sum::<f32>()
            };
            for b in 0..112 {
                let begin = start + b as f64 * us;
                let mid = begin + 0.5 * us;
                let s1 = energy(begin, mid);
                let s2 = energy(mid, begin + us);
                if s1 > s2 {
                    bits[b / 8] |= 0x80 >> (b % 8);
                }
            }
            i = start as usize + (112.0 * us) as usize;

            let df = bits[0] >> 3;
            if df != 17 && df != 18 {
                continue;
            }
            // Только честная чётность. Перебор одного бита давал десятки
            // ложных «бортов» из шума: на 20 млн кандидатов случайно
            // сходилось. Реальный борт шлёт кадры пачками, один потерянный
            // кадр не страшен.
            if !checksum_ok(&bits) {
                continue;
            }
            self.crc_ok += 1;
            self.df17 += 1;

            let msg = AdsbMessage {
                icao: ((bits[1] as u32) << 16) | ((bits[2] as u32) << 8) | bits[3] as u32,
                payload: bits[4..].to_vec(),
            };

            if let Some(cpr) = msg.cpr() {
                let now = std::time::Instant::now();
                if cpr.odd {
                    self.odd = Some((cpr, now));
                } else {
                    self.even = Some((cpr, now));
                }
                if let (Some((e, te)), Some((o, to))) = (self.even, self.odd) {
                    if te.elapsed().as_secs() < 10 && to.elapsed().as_secs() < 10 {
                        if let Some((lat, lon)) = cpr_global(&e, &o) {
                            *fix = Some((msg.icao, lat, lon));
                        }
                    }
                }
            }
            out.push(msg);
        }
        let _ = at;
    }
}

/// Значение огибающей в дробной позиции: линейная интерполяция между отсчётами.
#[cfg(test)]
fn mag_at(mag: &[f32], pos: f64) -> f32 {
    if mag.is_empty() {
        return 0.0;
    }
    let i = pos.floor();
    if i < 0.0 {
        return mag[0];
    }
    let i = i as usize;
    if i + 1 >= mag.len() {
        return mag[mag.len() - 1];
    }
    let f = (pos - i as f64) as f32;
    mag[i] * (1.0 - f) + mag[i + 1] * f
}

fn checksum_ok(bits: &[u8; 14]) -> bool {
    let mut crc: u32 = 0;
    for (i, byte) in bits.iter().enumerate() {
        for bit in 0..8 {
            let b = (byte >> (7 - bit)) & 1;
            let top = (crc >> 23) & 1;
            crc = ((crc << 1) & 0xFFFFFF) | b as u32;
            if top == 1 {
                crc ^= CRC_POLY;
            }
            let _ = i;
        }
    }
    crc == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callsign_from_known_message() {
        // 8D4840D6202CC371C32CE0576098 — известный пример: KLM1023
        let bytes = [
            0x8D, 0x48, 0x40, 0xD6, 0x20, 0x2C, 0xC3, 0x71, 0xC3, 0x2C, 0xE0, 0x57, 0x60, 0x98,
        ];
        let msg = AdsbMessage {
            icao: 0x4840D6,
            payload: bytes[4..].to_vec(),
        };
        assert_eq!(msg.callsign().as_deref(), Some("KLM1023"));
    }

    #[test]
    fn checksum_accepts_valid_message() {
        let bytes = [
            0x8D, 0x48, 0x40, 0xD6, 0x20, 0x2C, 0xC3, 0x71, 0xC3, 0x2C, 0xE0, 0x57, 0x60, 0x98,
        ];
        assert!(checksum_ok(&bytes));
    }

    #[test]
    fn checksum_rejects_broken_message() {
        let mut bytes = [
            0x8D, 0x48, 0x40, 0xD6, 0x20, 0x2C, 0xC3, 0x71, 0xC3, 0x2C, 0xE0, 0x57, 0x60, 0x98,
        ];
        bytes[5] ^= 0x01;
        assert!(!checksum_ok(&bytes));
    }


    /// Строит сигнал Mode S из байтов сообщения: преамбула и 112 бит по 0,5 мкс.
    fn synth_message(bytes: &[u8; 14], rate: f64, noise: f32) -> Vec<u8> {
        let us = rate / 1e6;
        let total = (150.0 * us) as usize;
        let mut amp = vec![0.0f32; total];

        fn mark(amp: &mut [f32], start_us: f64, us: f64, level: f32) {
            let len = (0.5 * us) as usize;
            let s = (start_us * us).round() as usize;
            for k in 0..len {
                if s + k < amp.len() {
                    // сглаживание по краям, как у настоящего импульса
                    // окно по центру импульса: при длине в один отсчёт край даёт ноль
                    let w = ((k as f32 + 0.5) / len as f32 * std::f32::consts::PI).sin();
                    amp[s + k] = amp[s + k].max(level * w);
                }
            }
        }

        for p in [0.0f64, 1.0, 3.5, 4.5] {
            mark(&mut amp, p, us, 1.0);
        }
        for b in 0..112usize {
            let bit = (bytes[b / 8] >> (7 - (b % 8))) & 1;
            // бит длится 1 мкс, ноль сдвинут на полмикросекунды
            let start = 8.0 + b as f64 + if bit == 1 { 0.0 } else { 0.5 };
            mark(&mut amp, start, us, 1.0);
        }

        let mut out = Vec::with_capacity(total * 2);
        let mut seed = 12345u32;
        for v in amp {
            seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
            let n = ((seed >> 16) & 0xff) as f32 / 255.0 - 0.5;
            let i = (v * 90.0 + 127.5 + n * noise).clamp(0.0, 255.0) as u8;
            let q = (127.5 + n * noise).clamp(0.0, 255.0) as u8;
            out.push(i);
            out.push(q);
        }
        out
    }

    /// Перебор сетки битов на живой записи: ищем, при каких настройках
    /// появляются настоящие кадры. Только для отладки, запускать вручную.
    #[test]
    #[ignore]
    fn sweep_live_capture() {
        let Ok(data) = std::fs::read("/tmp/adsb-iq.bin") else {
            eprintln!("живой записи нет");
            return;
        };
        let mut mag: Vec<f32> = Vec::new();
        for pair in data.chunks_exact(2) {
            let i = pair[0] as f32 - 127.5;
            let q = pair[1] as f32 - 127.5;
            mag.push((i * i + q * q).sqrt());
        }
        let mut sample: Vec<f32> = mag.iter().step_by(7).copied().collect();
        sample.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let noise = sample[sample.len() / 2];
        let us = 2.4f64;
        let high = (noise * 2.0).max(2.0);
        let mid = (noise * 1.35).max(1.6);
        let peak = |pos: f64, tol: f64| -> f32 {
            let lo = ((pos - tol).max(0.0) as usize).min(mag.len() - 1);
            let hi = (((pos + tol) as usize).min(mag.len() - 1)).max(lo);
            let mut m = 0.0f32;
            for k in lo..=hi {
                if mag[k] > m {
                    m = mag[k];
                }
            }
            m
        };

        let mut cands = Vec::new();
        let mut i = 0usize;
        let need = ((8.0 + 112.0) * us) as usize;
        while i + need < mag.len() && cands.len() < 2000 {
            if peak(i as f64, 0.4 * us) > high
                && peak(i as f64 + 1.0 * us, 0.35 * us) > high
                && peak(i as f64 + 3.5 * us, 0.35 * us) > mid
                && peak(i as f64 + 4.5 * us, 0.35 * us) > mid
                && peak(i as f64 + 2.25 * us, 0.3 * us) < high
                && peak(i as f64 + 5.5 * us, 0.3 * us) < high
            {
                cands.push(i);
                i += (112.0 * us) as usize;
            } else {
                i += 1;
            }
        }
        eprintln!("кандидатов {}", cands.len());

        for shift in [-0.4f64, -0.2, 0.0, 0.2, 0.4] {
            for scale in [0.97f64, 0.985, 1.0, 1.015, 1.03] {
                let mut hits = 0;
                for &base in cands.iter().take(1500) {
                    let mut bits = [0u8; 14];
                    let start = base as f64 + 8.0 * us + shift * us;
                    for b in 0..112 {
                        let begin = start + b as f64 * us * scale;
                        let half = 0.25 * us;
                        let mut e1 = 0.0;
                        let mut e2 = 0.0;
                        for k in 0..4 {
                            let f = (k as f64 + 0.5) / 4.0;
                            e1 += mag_at(&mag, begin + half * f);
                            e2 += mag_at(&mag, begin + half + half * f);
                        }
                        if e1 > e2 {
                            bits[b / 8] |= 0x80 >> (b % 8);
                        }
                    }
                    if checksum_ok(&bits) {
                        hits += 1;
                    }
                }
                if hits > 0 {
                    eprintln!("сдвиг {shift:+.1} мкс, масштаб {scale}: кадров {hits}");
                }
            }
        }
    }

    /// Живая запись с эфира: запускать вручную, нужен сигнал на 1090.
    #[test]
    #[ignore]
    fn decodes_live_capture_when_present() {
        let Ok(data) = std::fs::read("/tmp/adsb-iq.bin") else {
            eprintln!("живой записи нет, тест пропущен");
            return;
        };
        let rate = std::env::var("PRISMA_RATE")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(2_400_000.0);
        let mut demod = Demodulator::new();
        let mut out = Vec::new();
        let mut fix = None;
        for piece in data.chunks(262_144) {
            demod.process(piece, rate, &mut out, &mut fix);
        }
        eprintln!(
            "живая запись: преамбул {}, чётность {}, сообщений {}",
            demod.preambles,
            demod.crc_ok,
            demod.df17
        );
        assert!(demod.crc_ok > 0, "на живой записи ни одного кадра");
    }

    #[test]
    fn demodulates_synthesized_message() {
        let bytes = [
            0x8D, 0x48, 0x40, 0xD6, 0x20, 0x2C, 0xC3, 0x71, 0xC3, 0x2C, 0xE0, 0x57, 0x60, 0x98,
        ];
        let iq = synth_message(&bytes, 2_400_000.0, 12.0);

        let mut demod = Demodulator::new();
        let mut out = Vec::new();
        let mut fix = None;
        demod.process(&iq, 2_400_000.0, &mut out, &mut fix);

        assert!(demod.preambles > 0, "преамбула не найдена");
        assert!(
            !out.is_empty(),
            "сообщение не разобрано: преамбул {}, чётность {}",
            demod.preambles,
            demod.crc_ok
        );
        let msg = &out[0];
        assert_eq!(msg.icao, 0x4840D6, "борт разобран неверно");
        assert_eq!(msg.callsign().as_deref(), Some("KLM1023"));
    }

    #[test]
    fn cpr_global_known_pair() {
        // известная пара из документации dump1090: 52.2572, 3.91937
        let even = Cpr { odd: false, lat: 93000.0 / 131072.0, lon: 51372.0 / 131072.0, surface: false };
        let odd = Cpr { odd: true, lat: 74158.0 / 131072.0, lon: 50194.0 / 131072.0, surface: false };
        let (lat, lon) = cpr_global(&even, &odd).expect("координаты должны восстановиться");
        assert!((lat - 52.2572).abs() < 0.01, "широта {lat}");
        assert!((lon - 3.91937).abs() < 0.01, "долгота {lon}");
    }
}
