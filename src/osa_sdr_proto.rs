//! Кадры запуска ОСА103 в режиме SDR — сняты с нашего прибора.
//!
//! Образ регистров — 74 байта, а не 73, как в эталонном модуле: у прибора есть
//! лишний байт `E6` на 28-м месте, и весь хвост после него сдвинут на единицу.
//! С этим сдвигом наш кадр попадал в регистры режима, усиления АЦП и калибровки
//! и прибор отдавал шум. Плюс три поля оказались приборными: слово усиления
//! АЦП `0x770C`, калибровочная семёрка `63 87 7E 68 5C CC 34` и режим `0x1A`.
//!
//! Таблицы прибор ждёт в формате `05 04 01 00 04 00` + адрес, а не в типе
//! `0x01` из эталонного модуля; значения — те же пилы.

/// Длина образа регистров в кадре типа 0x03.
pub const CONFIG_IMAGE: usize = 74;

/// Приборные константы, снятые с нашего экземпляра.
const TAG: [u8; 4] = [0x19, 0x00, 0x08, 0xFF];
const TAG28: u8 = 0xE6;
const TAG29: [u8; 4] = [0x1F, 0x00, 0x40, 0xFF];
const ADC_GAIN: u16 = 0x770C;
const CAL: [u8; 7] = [0x63, 0x87, 0x7E, 0x68, 0x5C, 0xCC, 0x34];
const TAG57: u8 = 0x7A;
const TAG63: [u8; 5] = [0x00, 0x06, 0x00, 0x80, 0xFF];
const MODE: u8 = 0x1A;
const LEVEL: u8 = 0x13;

fn env_hex_u8(name: &str) -> Option<u8> {
    std::env::var(name)
        .ok()
        .and_then(|v| u8::from_str_radix(v.trim_start_matches("0x"), 16).ok())
}

/// Слово NCO: round(Гц · 2^31 / 10^8) — сверено с 32 снятыми кадрами.
fn nco_word(hz: f64) -> u32 {
    (hz * 21.474_836_48).round() as u32
}

/// Хвостовое слово: в снятом кадре 0x0C9060E7 при 19 619 500 Гц. Точная
/// подгонка даёт сдвиг 11716.58 Гц — константа выведена из снятого байта,
/// смысл поля (передающая сторона) не подтверждён.
fn tail_nco_word(hz: f64) -> u32 {
    ((hz + 11_716.58) * 10.737_418_24).round() as u32
}

/// Образ регистров прибора (74 байта).
///
/// `preamp` — предусилитель 14 дБ (бит 0 байта флагов); в снятом кадре флаги
/// равны `0x39`, то есть усилитель включён.
pub fn config_image(hz: f64, preamp: bool) -> [u8; CONFIG_IMAGE] {
    let mut q = [0u8; CONFIG_IMAGE];
    q[0..4].copy_from_slice(&TAG);
    q[4..8].copy_from_slice(&nco_word(hz).to_le_bytes());
    // Поправка на промежуточную частоту: приём идёт не на самой частоте
    // настройки, а со сдвигом. Значение подбирается замером по известному
    // сигналу (переменная окружения, по умолчанию без поправки).
    let lo_shift: f64 = std::env::var("PRISMA_OSA_LO_SHIFT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.0);
    let lo = (hz + lo_shift).round().max(0.0) as u64;
    q[8..12].copy_from_slice(&(lo as u32).to_le_bytes());
    q[12] = (lo >> 32) as u8;
    q[13] = 0x80; // приём
    q[14] = 0x03; // делители, группа 1
    q[15] = 0x07;
    q[20] = 0x03; // делители, группа 2
    q[21] = 0x07;
    q[26..28].copy_from_slice(&0x6258u16.to_le_bytes()); // тактовая константа
    q[28] = TAG28;
    q[29..33].copy_from_slice(&TAG29);
    q[33] = env_hex_u8("PRISMA_OSA_FLAGS").unwrap_or(0x38 | if preamp { 0x01 } else { 0x00 });
    q[37..39].copy_from_slice(&ADC_GAIN.to_le_bytes());
    q[45..52].copy_from_slice(&CAL);
    q[57] = TAG57;
    q[58..60].copy_from_slice(&0xAD01u16.to_le_bytes());
    q[62] = 0xC3;
    q[63..68].copy_from_slice(&TAG63);
    q[68] = env_hex_u8("PRISMA_OSA_MODE").unwrap_or(MODE);
    q[69..73].copy_from_slice(&tail_nco_word(hz).to_le_bytes());
    q[73] = LEVEL;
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
/// Восемь блоков несут одну непрерывную пилу: блоки 0–3 идут от 0x0555 до
/// 0x0D50, блок 4 нулевой, блок 5 — 169 нулей и 0…342, блоки 6–7 идут от
/// 0x0157 до 0x0554. Снятая с прибора таблица 0 начинается ровно с 0x0555.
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

/// Тело кадра таблицы в формате прибора: `05 04 01 00 04 00`, старший байт
/// адреса, 512 слов по два байта, два нуля в хвосте — ровно 1033 байта, как в
/// снятом обмене.
pub fn ramp_body(block: usize) -> Vec<u8> {
    let addr = ramp_addr(block);
    let mut b = Vec::with_capacity(1033);
    b.extend_from_slice(&[0x05, 0x04, 0x01, 0x00, 0x04, 0x00]);
    b.push((addr >> 8) as u8);
    for v in ramp_values(block) {
        b.push((v & 0xFF) as u8);
        b.push(((v >> 8) & 0x0F) as u8);
    }
    while b.len() < 1033 {
        b.push(0);
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Сверка с кадром, снятым с нашего прибора на 19 619 500 Гц.
    #[test]
    fn config_matches_vendor_frame() {
        let q = config_image(19_619_500.0, true);
        assert_eq!(&q[0..4], &[0x19, 0x00, 0x08, 0xFF]);
        assert_eq!(&q[4..8], &[0xF2, 0xEA, 0x1C, 0x19]); // NCO 0x191CEAF2
        assert_eq!(&q[8..12], &[0xAC, 0x5E, 0x2B, 0x01]); // LO 19 619 500
        assert_eq!(q[12], 0x00);
        assert_eq!(q[13], 0x80);
        assert_eq!(&q[26..28], &[0x58, 0x62]);
        assert_eq!(q[28], 0xE6);
        assert_eq!(&q[29..33], &[0x1F, 0x00, 0x40, 0xFF]);
        assert_eq!(q[33], 0x39);
        assert_eq!(&q[37..39], &[0x0C, 0x77]);
        assert_eq!(&q[45..52], &CAL);
        assert_eq!(q[57], 0x7A);
        assert_eq!(q[62], 0xC3);
        assert_eq!(&q[63..68], &[0x00, 0x06, 0x00, 0x80, 0xFF]);
        assert_eq!(q[68], 0x1A);
        assert_eq!(&q[69..73], &[0xE7, 0x60, 0x90, 0x0C]); // 0x0C9060E7
        assert_eq!(q[73], 0x13);
    }

    #[test]
    fn nco_tracks_frequency() {
        // Сверено по снятому кадру: 18 108 000 → 0x172DA123
        let q = config_image(18_108_000.0, true);
        assert_eq!(&q[4..8], &[0x23, 0xA1, 0x2D, 0x17]);
        assert_eq!(nco_word(100_000_000.0), 0x8000_0000);
    }

    #[test]
    fn preamp_flag_clears_bit0() {
        assert_eq!(config_image(10_000_000.0, false)[33] & 0x01, 0);
        assert_eq!(config_image(10_000_000.0, true)[33] & 0x01, 1);
    }

    #[test]
    fn ramp_tables_match_vendor_layout() {
        let b = ramp_body(0);
        assert_eq!(b.len(), 1033);
        assert_eq!(&b[0..6], &[0x05, 0x04, 0x01, 0x00, 0x04, 0x00]);
        assert_eq!(b[6], 0xC0); // старший байт адреса 0xC000
        assert_eq!(&b[7..11], &[0x55, 0x05, 0x56, 0x05]); // 0x0555, 0x0556
        assert_eq!(ramp_addr(7), 0xDC00);
    }
}
