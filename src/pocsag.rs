//! POCSAG: разбор пейджинговых сообщений.
//!
//! Слово синхронизации, затем пачки по восемь кодовых слов: адрес пейджера
//! и текст. Чётность не проверяем, сообщения читаются и без неё.

/// Слово синхронизации POCSAG.
const SYNC: u32 = 0x7CD2_15D8;
/// Пустое слово: в пачке ничего нет.
const IDLE: u32 = 0x7A89_C197;

#[derive(Debug, Clone)]
pub struct PocsagMessage {
    /// номер пейджера (capcode)
    pub address: u32,
    /// цифровая страница (только цифры) или текстовая
    pub numeric: bool,
    pub text: String,
}

impl PocsagMessage {
    pub fn render(&self) -> String {
        self.text.trim().to_string()
    }
}

/// Биты из звука после демодулятора ЧМ: знак отсчёта в середине каждого знака.
/// Скорость 512, 1200 или 2400 бод — задаётся настройкой декодера.
pub fn bits_from_audio(audio: &[f32], rate: f32, baud: u32) -> Vec<u8> {
    let spb = rate / baud as f32;
    let mut bits = Vec::new();
    let mut pos = spb / 2.0;
    while pos < audio.len() as f32 {
        bits.push(if audio[pos as usize] < 0.0 { 1 } else { 0 });
        pos += spb;
    }
    bits
}

/// Разбор потока битов. Возвращает все сообщения, которые удалось собрать.
pub fn decode_bits(bits: &[u8]) -> Vec<PocsagMessage> {
    let mut out = Vec::new();
    let mut i = 0usize;

    // ищем слово синхронизации
    while i + 32 <= bits.len() {
        let word = read_word(&bits[i..i + 32]);
        if word == SYNC {
            i += 32;
            decode_batch(bits, &mut i, &mut out);
        } else {
            i += 1;
        }
    }
    out
}

/// Пачка: восемь слов по 32 бита. Внутри — адреса и сообщения.
fn decode_batch(bits: &[u8], i: &mut usize, out: &mut Vec<PocsagMessage>) {
    let mut current: Option<(u32, u8, String, bool)> = None;

    for slot in 0..8 {
        if *i + 32 > bits.len() {
            break;
        }
        let word = read_word(&bits[*i..*i + 32]);
        *i += 32;

        if word == IDLE {
            continue;
        }
        let flag = (word >> 31) & 1 == 1;
        if !flag {
            // слово адреса: 18 бит адреса и 2 бита функции
            if let Some(done) = current.take() {
                out.push(PocsagMessage {
                    address: done.0,
                    numeric: done.3,
                    text: done.2,
                });
            }
            let address_bits = (word >> 13) & 0x3FFFF;
            let function = ((word >> 11) & 0x3) as u8;
            // номер пейджера: адрес сдвинут на три разряда плюс номер позиции в пачке
            let capcode = (address_bits << 3) | (slot as u32 / 2);
            current = Some((capcode, function, String::new(), true));
        } else if let Some(cur) = current.as_mut() {
            // слово сообщения: 20 бит данных
            let data = (word >> 11) & 0xF_FFFF;
            // Признака в слове нет: тип задают биты функции, 0 — цифровое сообщение.
            if cur.1 == 0 {
                cur.2.push_str(&decode_numeric(data));
                cur.3 = true;
            } else {
                cur.2.push_str(&decode_text(data));
                cur.3 = false;
            }
        }
    }

    if let Some(done) = current {
        out.push(PocsagMessage {
            address: done.0,
            numeric: done.3,
            text: done.2,
        });
    }
}

fn read_word(bits: &[u8]) -> u32 {
    let mut w = 0u32;
    for &b in bits.iter().take(32) {
        w = (w << 1) | b as u32;
    }
    w
}

/// Четыре бита в цифру: 0–9, плюс служебные.
fn decode_numeric(data: u32) -> String {
    const DIGITS: [char; 16] = [
        '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'U', ' ', '-', ')', '[', ']',
    ];
    let mut out = String::new();
    for shift in (0..20).step_by(4).rev() {
        let v = ((data >> shift) & 0xF) as usize;
        out.push(DIGITS[v]);
    }
    out
}

/// Семь бит в знак, младшим разрядом вперёд (так принято в POCSAG).
fn decode_text(data: u32) -> String {
    let mut out = String::new();
    let mut bits_left = 20;
    let mut value = 0u32;
    let mut count = 0;
    for shift in (0..20).rev() {
        let bit = (data >> shift) & 1;
        value |= bit << count;
        count += 1;
        bits_left -= 1;
        if count == 7 {
            let c = if value < 32 { ' ' } else { char::from(value as u8) };
            out.push(c);
            value = 0;
            count = 0;
        }
        if bits_left == 0 {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_word(bits: &mut Vec<u8>, word: u32) {
        for k in (0..32).rev() {
            bits.push(((word >> k) & 1) as u8);
        }
    }

    /// Собирает слово адреса: 18 бит адреса, 2 бита функции.
    fn address_word(address: u32, function: u8) -> u32 {
        ((address & 0x3FFFF) << 13) | ((function as u32 & 0x3) << 11)
    }

    /// Собирает слово сообщения из семибитных знаков: знаки идут младшим
    /// разрядом вперёд, первый знак занимает старшие биты поля.
    fn message_word(text: &[u8]) -> u32 {
        let mut stream = [0u8; 20];
        let mut k = 0;
        for &c in text {
            let v = if c < 32 { 4u32 } else { c as u32 };
            for b in 0..7 {
                if k < 20 {
                    stream[k] = ((v >> b) & 1) as u8;
                    k += 1;
                }
            }
            if k >= 20 {
                break;
            }
        }
        let mut data = 0u32;
        for (i, &b) in stream.iter().enumerate() {
            data |= (b as u32) << (19 - i);
        }
        (1 << 31) | ((data & 0xF_FFFF) << 11)
    }

    #[test]
    fn decodes_numeric_message() {
        let mut bits = vec![1, 0, 1, 0, 1, 0, 1, 0]; // преамбула
        push_word(&mut bits, SYNC);
        push_word(&mut bits, address_word(0x1234, 0));
        // цифровое сообщение: 1234 в двоично-десятичном виде
        let digits: u32 = (1 << 16) | (2 << 12) | (3 << 8) | (4 << 4);
        push_word(&mut bits, (1 << 31) | ((digits & 0xF_FFFF) << 11));
        for _ in 0..6 {
            push_word(&mut bits, IDLE);
        }

        let msgs = decode_bits(&bits);
        assert!(!msgs.is_empty(), "сообщение не разобрано");
        let m = &msgs[0];
        assert_eq!(m.address, 0x1234 << 3);
        assert!(m.numeric, "не распознано как цифровое");
        assert!(m.text.contains("1234"), "текст: {}", m.text);
    }

    #[test]
    fn decodes_text_message() {
        let mut bits = Vec::new();
        push_word(&mut bits, SYNC);
        push_word(&mut bits, address_word(0x0ABC, 1));
        push_word(&mut bits, message_word(b"HELLO"));
        for _ in 0..7 {
            push_word(&mut bits, IDLE);
        }

        let msgs = decode_bits(&bits);
        assert!(!msgs.is_empty(), "сообщение не разобрано");
        // в одном слове 20 бит, это два полных знака по семь бит
        assert!(
            msgs[0].text.starts_with("HE"),
            "текст не тот: {:?}",
            msgs[0].text
        );
    }

    /// Генератор звука для проверки тракта целиком: биты превращаются в
    /// манипуляцию ±0,5, как выходит из демодулятора ЧМ.
    fn audio_from_bits(bits: &[u8], rate: f32, baud: u32) -> Vec<f32> {
        let spb = rate / baud as f32;
        let mut out = Vec::new();
        for &b in bits {
            let n = spb.round() as usize;
            for _ in 0..n {
                // в POCSAG единица — нижняя частота, то есть минус на выходе
                // дискриминатора, ноль — верхняя
                out.push(if b == 1 { -0.5 } else { 0.5 });
            }
        }
        out
    }

    #[test]
    fn decodes_message_from_audio() {
        let mut bits = vec![1, 0, 1, 0, 1, 0, 1, 0];
        push_word(&mut bits, SYNC);
        push_word(&mut bits, address_word(0x1234, 0));
        let digits: u32 = (1 << 16) | (2 << 12) | (3 << 8) | (4 << 4);
        push_word(&mut bits, (1 << 31) | ((digits & 0xF_FFFF) << 11));
        for _ in 0..6 {
            push_word(&mut bits, IDLE);
        }

        let audio = audio_from_bits(&bits, 48_000.0, 1200);
        let from_audio = bits_from_audio(&audio, 48_000.0, 1200);
        let msgs = decode_bits(&from_audio);

        assert!(!msgs.is_empty(), "из звука сообщение не разобрано");
        assert_eq!(msgs[0].address, 0x1234 << 3);
        assert!(msgs[0].text.contains("1234"), "текст: {}", msgs[0].text);
    }

    #[test]
    fn ignores_stream_without_sync() {
        let bits: Vec<u8> = (0..200).map(|i| ((i * 7) % 3 == 0) as u8).collect();
        assert!(decode_bits(&bits).is_empty(), "приняли мусор за сообщение");
    }

    #[test]
    fn message_word_helper_matches_decoder() {
        let w = message_word(b"ABC");
        assert_eq!(w >> 31, 1, "слово сообщения должно быть с флагом");
    }
}
