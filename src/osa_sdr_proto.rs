//! Кадры запуска ОСА103 в режиме SDR.
//!
//! Разметка восстановлена по независимой реализации протокола (модуль
//! `osa103_source` из SDR++Brown), которая сверена с живым прибором: кадр
//! конфигурации типа 0x03 и восемь таблиц типа 0x01, после которых ПЛИС
//! начинает отдавать настоящие пары I/Q.
//!
//! Раньше мы отправляли кадр типа 0x04 (режим анализатора) — прибор честно
//! выдавал вещественный поток, а мы безуспешно искали в нём квадратуру.

/// Длина образа регистров в кадре типа 0x03.
pub const CONFIG_IMAGE: usize = 73;

/// Постоянные байты калибровки из снятых кадров.
const CAL: [u8; 6] = [0x54, 0x76, 0x95, 0x97, 0x23, 0xDD];

/// Слово NCO: round(Гц · 2^31 / 10^8).
fn nco_word(hz: f64) -> u32 {
    (hz * 21.474_836_48).round() as u32
}

/// Хвостовое слово NCO: round((Гц − 16 кГц) · 2^31 / 2·10^8).
fn tail_nco_word(hz: f64) -> u32 {
    ((hz - 16_000.0) * 10.737_418_24).round() as u32
}

/// Образ регистров прибора (73 байта).
///
/// `preamp` — предусилитель 14 дБ (бит 0 байта флагов). В снятом с прибора
/// кадре байт флагов равен `0x39`, то есть выставлены биты 0, 3, 4 и 5;
/// биты 1 и 2 (вход 50 Ом и дитер АЦП) в том сеансе были сняты. Неизменную
/// часть берём из кадра как есть, а не из описания.
pub fn config_image(hz: f64, preamp: bool) -> [u8; CONFIG_IMAGE] {
    let mut q = [0u8; CONFIG_IMAGE];
    q[0..4].copy_from_slice(&[0x18, 0x00, 0x08, 0xFF]);
    q[4..8].copy_from_slice(&nco_word(hz).to_le_bytes());
    let lo = hz.round() as u64;
    q[8..12].copy_from_slice(&(lo as u32).to_le_bytes());
    q[12] = (lo >> 32) as u8;
    q[13] = 0x80; // приём
    q[14] = 0x03; // делители, группа 1
    q[15] = 0x07;
    q[20] = 0x03; // делители, группа 2
    q[21] = 0x07;
    q[26..28].copy_from_slice(&0x6258u16.to_le_bytes()); // тактовая константа (Mini)
    q[28..32].copy_from_slice(&[0x1F, 0x00, 0x40, 0xFF]);
    // флаги фронтенда: неизменная часть 0x38 из снятого кадра, бит 0 — усилитель
    q[32] = 0x38 | if preamp { 0x01 } else { 0x00 };
    q[46..52].copy_from_slice(&CAL);
    q[56] = 0x82;
    q[57..59].copy_from_slice(&0xAD01u16.to_le_bytes());
    q[61] = 0xC3;
    q[62..67].copy_from_slice(&[0x00, 0x06, 0x00, 0x80, 0xFF]);
    q[67] = 0x1D; // режим из снятых кадров
    q[68..72].copy_from_slice(&tail_nco_word(hz).to_le_bytes());
    q[72] = 0x13; // уровень передачи, для приёма не используется
    q
}

/// Тело кадра конфигурации: тип 0x03 + образ регистров.
pub fn config_body(hz: f64, preamp: bool) -> Vec<u8> {
    let mut b = Vec::with_capacity(1 + CONFIG_IMAGE);
    b.push(0x03);
    b.extend_from_slice(&config_image(hz, preamp));
    b
}

/// Значения одной таблицы (512 двенадцатибитных слов).
///
/// В снятом запуске восемь блоков несут одну непрерывную пилу: блоки 0–3 идут
/// от 0x0555 до 0x0D50, блок 4 нулевой, блок 5 — 169 нулей и 0…342, блоки 6–7
/// идут от 0x0157 до 0x0554. Без этих таблиц прибор поток не начинает.
pub fn ramp_values(block: usize) -> [u16; 512] {
    let mut v = [0u16; 512];
    for (i, slot) in v.iter_mut().enumerate() {
        *slot = match block {
            0 => 0x0555 + i as u16,
            1 => 0x0754 + i as u16,
            2 => 0x0953 + i as u16,
            3 => 0x0B52 + i as u16,
            4 => 0,
            5 => {
                if i < 169 {
                    0
                } else {
                    (i - 169) as u16
                }
            }
            6 => 0x0157 + i as u16,
            _ => 0x0356 + i as u16,
        };
    }
    v
}

/// Адрес блока таблиц: 0xC000 + номер · 0x400.
pub fn ramp_addr(block: usize) -> u16 {
    0xC000u16.wrapping_add((block as u16) * 0x400)
}

/// Тело кадра таблицы: тип 0x01, `00 04`, адрес, 512 слов (младшие 12 бит).
pub fn ramp_body(block: usize) -> Vec<u8> {
    let mut b = Vec::with_capacity(1 + 4 + 1024);
    b.push(0x01);
    b.extend_from_slice(&[0x00, 0x04]);
    b.extend_from_slice(&ramp_addr(block).to_le_bytes());
    for v in ramp_values(block) {
        b.push((v & 0xFF) as u8);
        b.push(((v >> 8) & 0x0F) as u8);
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Сверка с кадром, снятым с работающего прибора: частота 9 108 500 Гц.
    #[test]
    fn config_matches_captured_frame() {
        let q = config_image(9_108_500.0, true);
        assert_eq!(&q[0..4], &[0x18, 0x00, 0x08, 0xFF]);
        // NCO = 0x0BA8AC5C
        assert_eq!(&q[4..8], &[0x5C, 0xAC, 0xA8, 0x0B]);
        // LO = 9 108 500 в младших четырёх байтах, старший нулевой
        assert_eq!(&q[8..13], &[0x14, 0xFC, 0x8A, 0x00, 0x00]);
        assert_eq!(q[13], 0x80);
        assert_eq!(q[32], 0x39); // усилитель включён — как в снятом кадре
        assert_eq!(&q[46..52], &CAL);
        assert_eq!(q[67], 0x1D);
        // хвостовое слово NCO = 0x05D1B717
        assert_eq!(&q[68..72], &[0x17, 0xB7, 0xD1, 0x05]);
    }

    #[test]
    fn preamp_flag_clears_bit0() {
        assert_eq!(config_image(100_000_000.0, false)[32] & 0x01, 0);
        assert_eq!(config_image(100_000_000.0, true)[32] & 0x01, 1);
        // NCO на 100 МГц равен ровно 0x80000000
        assert_eq!(&config_image(100_000_000.0, true)[4..8], &[0x00, 0x00, 0x00, 0x80]);
    }

    #[test]
    fn ramp_blocks_follow_capture() {
        assert_eq!(ramp_addr(0), 0xC000);
        assert_eq!(ramp_addr(7), 0xDC00);
        assert_eq!(ramp_values(0)[0], 0x0555);
        assert_eq!(ramp_values(0)[511], 0x0754);
        assert_eq!(ramp_values(4)[100], 0);
        assert_eq!(ramp_values(5)[0], 0);
        assert_eq!(ramp_values(5)[169], 0);
        assert_eq!(ramp_values(5)[511], 342);
        assert_eq!(ramp_values(7)[511], 0x0555);
        // тело кадра: тип, служебные 00 04, адрес, 512 слов по два байта
        let b = ramp_body(6);
        assert_eq!(b.len(), 1 + 4 + 1024);
        assert_eq!(b[0], 0x01);
        assert_eq!(&b[1..3], &[0x00, 0x04]);
        assert_eq!(&b[3..5], &0xD800u16.to_le_bytes());
        assert_eq!(b[5], 0x57);
        assert_eq!(b[6], 0x01);
    }
}
