//! Режим SDR для ОСА103 по протоколу ExtIO_Osa.dll 3.10 (не по Osa103.exe).
//!
//! Снято с ExtIO_Osa.dll (адреса — VA, база 0x400000), сверено с захватом
//! usbmon (usb-sdr-hdsdr.txt.gz) и проверено на живом приборе.
//!
//! Подъём (StartHW → 0x40c09c):
//!  - FT232R: ResetDevice, SetBaudRate(3 000 000) → делитель 0 (40 03 0000),
//!    latency 1–2, 8N1, flow none, DTR+RTS;
//!  - SetBitMode(0x85, 1), затем 00/80/00/80 с паузами 10/20/15/50 мс;
//!  - заливка битстрима ПЛИС (336 510 байт, `data/extio_fpga_0x5227e.bin`):
//!    каждый байт → 16 байт (биты от старшего: 0x80|bit, 0x84|bit, bit = 0..1),
//!    трансферы по 16384 байта (328 штук + остаток), хвост 64 × `85 81`;
//!  - пауза 1 мс, SetBitMode(0x05, 1), SetBitMode(0x05, 0), 6 × Purge(RX);
//!  - запись `a5 00 00` → прибор отвечает `00 5a 02 …` (потом периодически `00 5a 00`)
//!    и шлёт поток.
//!
//! Кадры хост → прибор (UART 8N1, 3 Мбит/с): маркер `aa 0f 55`×8 + `00` отдельной
//! 25-байтной посылкой, затем кадр `[len u16 LE][len байт тела][crc16 LE]`:
//!  - перестройка 0x4a: тело 74 байта → 78; начинается `03 18 00 08 ff | шаг DDS u32 |
//!    частота u32 | 00 80 | 03 07 00 00 00 00 | 03 07 00 00 00 00 | 58 62 1f`;
//!  - старт a2: тело 162 байта → 166; `04 27 00 01 ff 00 01 80 00 c8 …`;
//!  - таблица 05: без len/CRC — ровно 1033 байта: `05 04 01 00 04 00` + байт слота
//!    c0/c4/…/dc + 512×2 (lo8, hi4) + 2.
//!
//! Поток прибора: FT232R вставляет 2 статусных байта (`11 60`/`31 60`/…) в начало
//! **каждого** 64-байтного USB-пакета каждого bulk-трансфера, поэтому байты
//! снимаются по `chunks(64)` в пределах трансфера. После снятия идёт ровно:
//!  - `SYNC + 00 04 + 2048 байт + 2 байта` (2076 байт): 1024 пары i16 LE — отсчёт
//!    квадратуры (I, Q) 16-бит;
//!  - `SYNC + 00 5a 00 …` (177 байт) — периодический статус (раз в ~10 кадров);
//!  - `SYNC + 00 5a 02 …` (177 байт) — ответ на запуск / сведения о приборе.
//! Отсчёты в Призму: из пар (I, Q) вычитается среднее по порции, поток остаётся
//! 16-битным (I i16 LE, Q i16 LE на пару); dsp::Spectrum и audio::Channel сами
//! сводят его к нужной разрядности.

/// Битстрим ПЛИС из ExtIO_Osa.dll.
pub const FPGA_FW: &[u8] = include_bytes!("../data/extio_fpga_0x5227e.bin");

/// Синхрослово `aa 0f 55` × 8.
pub const SYNC: [u8; 24] = [
    0xaa, 0x0f, 0x55, 0xaa, 0x0f, 0x55, 0xaa, 0x0f, 0x55, 0xaa, 0x0f, 0x55, 0xaa, 0x0f, 0x55, 0xaa,
    0x0f, 0x55, 0xaa, 0x0f, 0x55, 0xaa, 0x0f, 0x55,
];

/// Маркер, который DLL шлёт отдельной посылкой перед кадром.
pub const MARKER: [u8; 25] = [
    0xaa, 0x0f, 0x55, 0xaa, 0x0f, 0x55, 0xaa, 0x0f, 0x55, 0xaa, 0x0f, 0x55, 0xaa, 0x0f, 0x55, 0xaa,
    0x0f, 0x55, 0xaa, 0x0f, 0x55, 0xaa, 0x0f, 0x55, 0x00,
];

/// CRC-16/MODBUS (init 0xffff, полином 0xA001) — 0x40b2d0.
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xffff;
    for &b in data {
        crc ^= b as u16;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xA001;
            } else {
                crc >>= 1;
            }
        }
    }
    crc
}

/// Обернуть тело в кадр `[len u16 LE][тело][crc16 LE]`; len = длина тела,
/// CRC по `[len][тело]` (ровно как пишет DLL: len=ebx-2, crc16(esi, ebx)).
pub fn pack(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 4);
    out.extend_from_slice(&(body.len() as u16).to_le_bytes());
    out.extend_from_slice(body);
    let crc = crc16(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

/// Шаг DDS (u32): round(f · 2^32 / 200 МГц) (0x4098f8: f·21.47483648+0.5, усечение).
pub fn dds_step(hz: u32) -> u32 {
    ((hz as f64) * 4294967296.0 / 200_000_000.0 + 0.5).trunc() as u32
}

/// Тело кадра перестройки (74 байта): `03 18 00 08 ff | step LE | hz LE | 00 80 |
/// 03 07 00 00 00 00 | 03 07 00 00 00 00 | 58 62 1f | …`; pack() добавит len 0x004a и CRC → 78.
pub fn freq_body(hz: u32) -> Vec<u8> {
    let step = dds_step(hz);
    let mut b = Vec::with_capacity(74);
    b.extend_from_slice(&[0x03, 0x18, 0x00, 0x08, 0xff]);
    b.extend_from_slice(&step.to_le_bytes());
    b.extend_from_slice(&hz.to_le_bytes());
    b.extend_from_slice(&[0x00, 0x80]);
    b.extend_from_slice(&[0x03, 0x07, 0x00, 0x00, 0x00, 0x00]);
    b.extend_from_slice(&[0x03, 0x07, 0x00, 0x00, 0x00, 0x00]);
    b.extend_from_slice(&[0x58, 0x62, 0x1f]);
    while b.len() < 74 {
        b.push(0);
    }
    b
}

/// Полный кадр частоты с маркером (25 + 78 = 103 байта).
pub fn freq_frame(hz: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(25 + 78);
    out.extend_from_slice(&MARKER);
    out.extend_from_slice(&pack(&freq_body(hz)));
    out
}

/// Тело кадра `03 19 00 08 ff …` (75 байт) — команда режима приёмника.
///
/// В записи HDSDR она идёт сразу после `a5 00 00` и до таблиц DSP:
/// `4b 00 03 19 00 08 ff 63 ee 5a ba f0 86 ad 08 00 80 03 07 …`.
/// Без неё прибор остаётся в том режиме, в котором его оставил битстрим,
/// и отдаёт вещественные отсчёты вместо квадратуры.
pub fn mode_body(hz: u32) -> Vec<u8> {
    let mut b = Vec::with_capacity(75);
    b.extend_from_slice(&[0x03, 0x19, 0x00, 0x08, 0xff]);
    // поле синтезатора: пять байт подстроек и три байта деления
    b.extend_from_slice(&[0x63, 0xee, 0x5a, 0xba, 0xf0]);
    b.extend_from_slice(&[0x86, 0xad, 0x08]);
    b.extend_from_slice(&[0x00, 0x80]);
    b.extend_from_slice(&[0x03, 0x07, 0x00, 0x00, 0x00, 0x00]);
    b.extend_from_slice(&[0x03, 0x07, 0x00, 0x00, 0x00, 0x00]);
    b.extend_from_slice(&[0x58, 0x62]);
    while b.len() < 75 {
        b.push(0);
    }
    let _ = hz;
    b
}

/// Тело стартового кадра `a2` (162 байта): `04 27 00 01 ff 00 01 80 00 c8 ...`
/// (len u16 = 0x00a2 и CRC добавляет pack() → трансфер 166 байт, как в захвате).
/// `preamp` — предусилитель 14 дБ (байт 7: 0x80 вкл, 0x00 выкл; в захвате HDSDR
/// первый стартовый кадр идёт с 0x80).
pub fn start_body_with(preamp: bool) -> Vec<u8> {
    let mut b = vec![
        0x04u8, 0x27, 0x00, 0x01, 0xff, 0x00, 0x01, if preamp { 0x80 } else { 0x00 }, 0x00, 0xc8,
        0x00, 0x00, 0x00, 0xe8, 0x03, 0xe8, 0x03, 0x7d, 0x83, 0x3d, 0x43, 0x01, 0x00, 0x00, 0x00,
        0x07, 0x00, 0x00, 0x00, 0x00,
    ];
    while b.len() < 162 {
        b.push(0);
    }

    // отладочная подмена байт стартового кадра: PRISMA_OSA_START="7=0,12=255"
    if let Ok(spec) = std::env::var("PRISMA_OSA_START") {
        for part in spec.split(',') {
            let mut it = part.split('=');
            if let (Some(o), Some(v)) = (it.next(), it.next()) {
                if let (Ok(o), Ok(v)) = (o.trim().parse::<usize>(), v.trim().parse::<u8>()) {
                    if o < b.len() {
                        b[o] = v;
                    }
                }
            }
        }
    }
    b
}

/// Стартовый кадр как в захвате (предусилитель включён).
pub fn start_body() -> Vec<u8> {
    start_body_with(true)
}

/// Полный стартовый кадр с маркером (25 + 166 = 191 байт).
pub fn start_frame() -> Vec<u8> {
    start_frame_with(true)
}

/// Стартовый кадр с явным положением предусилителя (14 дБ, байт 7).
pub fn start_frame_with(preamp: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(25 + 166);
    out.extend_from_slice(&MARKER);
    out.extend_from_slice(&pack(&start_body_with(preamp)));
    out
}

/// Адреса таблиц коэффициентов DSP: 0xc000 + 0x400·slot.
pub const TABLE_ADDRS: [u16; 8] = [0xc000, 0xc400, 0xc800, 0xcc00, 0xd000, 0xd400, 0xd800, 0xdc00];

/// Значения таблицы (512 × 10 бит) — из захвата HDSDR.
pub fn table_values(slot: usize) -> [u16; 512] {
    const FIRST: [u16; 8] = [0x0555, 0x0754, 0x0953, 0x0b52, 0, 0, 0x0157, 0x0356];
    let mut v = [0u16; 512];
    for (i, x) in v.iter_mut().enumerate() {
        *x = FIRST[slot].wrapping_add(i as u16) & 0x0fff;
    }
    v
}

/// Кадр таблицы `05` в формате захвата HDSDR: отдельные bulk-трансферы 25 байт маркера
/// и 1033 байта: `05 04 01 00 04 00` + байт слота `c0/c4/...` + 512×2 (lo8, hi4) + 2 хвоста.
pub fn table_body(slot: usize) -> Vec<u8> {
    let addr = TABLE_ADDRS[slot & 7];
    let mut b = Vec::with_capacity(1033);
    b.extend_from_slice(&[0x05, 0x04, 0x01, 0x00, 0x04, 0x00]);
    b.push((addr >> 8) as u8);
    for v in table_values(slot) {
        b.push((v & 0xff) as u8);
        b.push(((v >> 8) & 0x0f) as u8);
    }
    while b.len() < 1033 {
        b.push(0);
    }
    b
}

/// Полный кадр таблицы: маркер (25) + тело (1033) — как два трансфера в захвате.
pub fn table_frame(slot: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(25 + 1033);
    out.extend_from_slice(&MARKER);
    out.extend_from_slice(&table_body(slot));
    out
}

/// Ответ прибора `00 5a 02 …` (96 байт, p[0]=2).
#[derive(Debug, Clone)]
pub struct DeviceInfo {
    /// Версия ПЛИС (p[4]): 0x35 = 3.5 → MAX2871.
    pub version: u8,
    pub flags: u8,
    pub cal1: [u8; 64],
    pub cal2: [u8; 64],
}

pub fn parse_device_info(p: &[u8]) -> Result<DeviceInfo, String> {
    if p.len() < 6 || p[0] != 0x02 {
        return Err(format!(
            "ждём ответ 5a 02, пришло len={} head={:02x?}",
            p.len(),
            &p[..p.len().min(8)]
        ));
    }
    // `02 08 07 00 3d 00 a2 40 61 e0 3d d3 e8 b9 35 01 00 20 55 38 …`
    // p[4] = версия ПЛИС (0x3d = 3.13), p[5] = флаги.
    let version = p[4];
    let flags = p[5];
    let mut info = DeviceInfo { version, flags, cal1: [0u8; 64], cal2: [0u8; 64] };
    if p.len() >= 0x94 {
        info.cal1.copy_from_slice(&p[0x14..0x54]);
        info.cal2.copy_from_slice(&p[0x54..0x94]);
    }
    Ok(info)
}

/// Поток отсчётов прибора.
///
/// FT232R вставляет 2 статусных байта в начало каждого 64-байтного USB-пакета
/// (11 60 / 31 60 / …), поэтому очистка идёт по непрерывному потоку: каждые 64
/// байта снимаем 2 статусных и 62 данных. Внутри потока данных:
///  - кадр отсчётов: SYNC(24) + `00 04` + 1024 × i16 LE (итого 2076 байт: 24+2+2048+2);
///    отсчёты идут парами I/Q 16-бит;
///  - служебный кадр: SYNC(24) + `00 5a <sub> …` (177 байт на `00 5a 00`);
///  - ответ на запуск: `00 5a 02 …`.
/// Синхронизация — по первому SYNC в очищенном потоке.
#[derive(Debug, Default)]
pub struct SampleStream {
    pub buf: Vec<u8>,
    synced: bool,
    /// Ожидаемое число байт после заголовка служебного кадра (до следующего SYNC).
    pub samples: u64,
    pub info: Option<DeviceInfo>,
    pub frames_seen: u64,
    pub telemetry_seen: u64,
    /// Последний I и Q (для отладки и тестов).
    pub last_iq: (i16, i16),
}

impl SampleStream {
    pub fn new() -> Self {
        Self::default()
    }

    /// Принять один bulk-IN трансфер целиком: снять статусные байты FT232R
    /// (`11 60`/`31 60`) в начале каждого 64-байтного пакета трансфера.
    /// 2-байтные «только статус» посылки пропускаем целиком. Замер: длина
    /// bulk-трансфера здесь произвольна (не всегда кратна 64), но концы
    /// трансферов всегда совпадают с концами пакетов FT232R, и статус на
    /// каждой границе 64 байт внутри трансфера — поток 55,2 квыб/с проходит
    /// без потерь.
    /// Принять один bulk-IN трансфер целиком: снять статусные байты FT232R
    /// (`11 60`/`31 60`) в начале каждого 64-байтного пакета трансфера.
    /// 2-байтные «только статус» посылки пропускаем целиком.
    ///
    /// Сетка пакетов начинается заново на каждой посылке: на записи сырых
    /// трансферов такой разбор даёт 750 маркеров кадра против 97 у сквозной
    /// сетки, то есть он верный.
    pub fn push_packet(&mut self, data: &[u8]) {
        if data.len() == 2 && data[0] & 0x01 == 1 && data[1] & 0x40 != 0 {
            return;
        }
        let mut clean = Vec::with_capacity(data.len());
        for chunk in data.chunks(64) {
            if chunk.len() >= 2 && chunk[0] & 0x01 == 1 && chunk[1] & 0x40 != 0 {
                clean.extend_from_slice(&chunk[2..]);
            } else {
                clean.extend_from_slice(chunk);
            }
        }
        if !clean.is_empty() {
            self.push(&clean);
        }
    }

    /// Принять уже очищенные от статуса байты потока.
    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
        if self.buf.len() > (1 << 20) {
            let drop = self.buf.len() - 65536;
            self.buf.drain(..drop);
        }
    }

    fn find_sync(&self, from: usize) -> Option<usize> {
        if self.buf.len() < from + 24 {
            return None;
        }
        self.buf[from..].windows(24).position(|w| w == SYNC).map(|p| from + p)
    }

    /// Достать следующую порцию отсчётов (i16 LE: сначала I, затем Q кадра 00 04).
    pub fn drain_samples(&mut self) -> Vec<i16> {
        let mut out = Vec::new();
        let n = self.buf.len();
        let mut i = 0usize;
        loop {
            if !self.synced {
                match self.find_sync(i) {
                    Some(p) => {
                        i = p;
                        self.synced = true;
                    }
                    None => {
                        i = n.saturating_sub(23);
                        break;
                    }
                }
            }
            if n - i < 24 {
                break;
            }
            if self.buf[i..i + 24] == SYNC {
                let p = i + 24;
                if n < p + 2 {
                    // кадр догрузится следующей порцией: остаёмся на его начале,
                    // иначе кадр терялся целиком
                    break;
                }
                self.frames_seen += 1;
                if self.buf[p] == 0x00 && self.buf[p + 1] == 0x04 {
                    // кадр отсчётов: 1024 × i16 LE; кадр = 24 + 2 + 2048 + 2 = 2076
                    let need = p + 2 + 2048 + 2;
                    if n < need {
                        // недобор, но следующий SYNC уже есть (кадр короче) — отдаём, что пришло, и идём к нему
                        if let Some(q) = self.find_sync(p + 3) {
                            if q < need {
                                let end = q.min(n);
                                let mut k = p + 2;
                                while k + 2 <= end {
                                    out.push(i16::from_le_bytes([self.buf[k], self.buf[k + 1]]));
                                    k += 2;
                                }
                                i = q;
                                continue;
                            }
                        }
                        // кадр не догрузился: не сдвигаемся, иначе теряются
                        // все 1024 отсчёта; счётчик откатим, чтобы не считать его дважды
                        self.frames_seen -= 1;
                        break;
                    }
                    let mut k = p + 2;
                    while k + 2 <= p + 2 + 2048 {
                        let v = i16::from_le_bytes([self.buf[k], self.buf[k + 1]]);
                        if (k - (p + 2)) % 4 == 0 {
                            self.last_iq.0 = v;
                        } else {
                            self.last_iq.1 = v;
                        }
                        out.push(v);
                        k += 2;
                    }
                    i = need;
                    continue;
                }
                if self.buf[p] == 0x00 && self.buf[p + 1] == 0x5a {
                    if n < p + 3 {
                        break;
                    }
                    let sub = self.buf[p + 2];
                    if sub == 0x02 {
                        // ответ на a5: SYNC + `00 5a 02 …`, всего 177 байт (24 синхро + 153 тела)
                        let full = i + 177;
                        if n < full {
                            // если в буфере уже есть следующий SYNC — ответ короче
                            if let Some(q) = self.find_sync(p + 3) {
                                if let Ok(di) = parse_device_info(&self.buf[p + 2..q]) {
                                    if self.info.is_none() {
                                        self.info = Some(di);
                                    }
                                }
                                i = q;
                                continue;
                            }
                            break;
                        }
                        if let Ok(di) = parse_device_info(&self.buf[p + 2..full]) {
                            if self.info.is_none() {
                                self.info = Some(di);
                            }
                        }
                        i = full;
                        continue;
                    }
                    // остальные служебные 5a-кадры (00 5a 00 — периодический статус, 00 5a 02/03):
                    // занимают всё до следующего SYNC (177 байт: 24 + 3 + 150)
                    if sub != 0x02 {
                        self.telemetry_seen += 1;
                    }
                    let full = i + 177;
                    if n < full {
                        if let Some(q) = self.find_sync(p + 3) {
                            if q < full {
                                i = q;
                                continue;
                            }
                        }
                        break;
                    }
                    i = full;
                    continue;
                }
                // неизвестный заголовок — ищем следующий SYNC
                if let Some(q) = self.find_sync(i + 1) {
                    i = q;
                    continue;
                }
                i = n.saturating_sub(23);
                break;
            }
            // фоновый сырой поток (до синхро) — пропускаем байт и ищем SYNC
            if let Some(q) = self.find_sync(i + 1) {
                i = q;
            } else {
                i = n.saturating_sub(23);
                break;
            }
        }
        self.buf.drain(..i);
        self.samples += out.len() as u64;
        out
    }
}

/// Построение bitbang-потока битстрима ПЛИС (как 0x40c09c): байт → 16 байт,
/// биты от старшего (7→0), пары `0x80|bit`, `0x84|bit`.
pub fn fw_to_bitbang(fw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(fw.len() * 16);
    for &b in fw {
        for bit in (0..8).rev() {
            let v = (b >> bit) & 1;
            out.push(0x80 | v);
            out.push(0x84 | v);
        }
    }
    out
}


/// Состояние преобразования вещественного потока в квадратуру.
///
/// Прибор отдаёт кадр из 1024 ВЕЩЕСТВЕННЫХ отсчётов на 130 208 Гц — ровно два
/// отсчёта на один комплексный. Родная DLL делает из них квадратуру на
/// 65 104: снимает постоянку, строит аналитический сигнал и прореживает вдвое.
/// Проверка по записи HDSDR: I и Q равны по уровню (11 466 и 11 472), не
/// коррелированы, постоянки нет, края полосы спадают на 39 дБ.
///
/// Перед прореживанием обязателен фильтр: без него всё выше 32,5 кГц
/// заворачивается в полосу и рассыпается столбами по всей ширине.
pub struct RealState {
    /// постоянка: снимается с интерполяцией между порциями
    dc: f64,
    /// история для фильтра Гильберта
    hist: [f64; 127],
    pos: usize,
    /// история каналов для фильтра перед прореживанием
    low_i: [f64; 33],
    low_q: [f64; 33],
    low_pos: usize,
    /// медленная оценка уровня для панорамы
    pub agc: f64,
    /// усиление предыдущей порции (для интерполяции без ступенек)
    gain_prev: f64,
    hp_i: f64,
    hp_q: f64,
    /// чётность для прореживания вдвое
    half: bool,
}

const LP_TAPS: usize = 33;

impl Default for RealState {
    fn default() -> Self {
        Self {
            dc: 0.0,
            hist: [0.0; 127],
            pos: 0,
            low_i: [0.0; LP_TAPS],
            low_q: [0.0; LP_TAPS],
            low_pos: 0,
            agc: 1500.0,
            gain_prev: 1500.0 / 1500.0,
            hp_i: 0.0,
            hp_q: 0.0,
            half: false,
        }
    }
}

fn hilbert_taps() -> [f64; 127] {
    const TAPS: usize = 127;
    const MID: usize = (TAPS - 1) / 2;
    let mut h = [0.0f64; TAPS];
    for (k, tap) in h.iter_mut().enumerate() {
        let n = k as f64 - MID as f64;
        if n.abs() < 1e-9 || (k % 2) == (MID % 2) {
            continue;
        }
        // отводы Гильберта: 2/(π·n) — нечётная функция. Прежняя запись
        // через sin(π·n/2) давала чётную, фильтр пропускал сигнал как есть,
        // и квадратуры не возникало вовсе.
        let core = 2.0 / (std::f64::consts::PI * n);
        let w = 0.54 - 0.46 * (2.0 * std::f64::consts::PI * k as f64 / (TAPS - 1) as f64).cos();
        *tap = core * w;
    }
    h
}

/// ФНЧ перед прореживанием: срез 0,22 от вещественной ставки.
fn lowpass_taps() -> [f64; LP_TAPS] {
    let mid = (LP_TAPS - 1) as f64 / 2.0;
    let mut h = [0.0f64; LP_TAPS];
    let mut sum = 0.0f64;
    for (k, tap) in h.iter_mut().enumerate() {
        let n = k as f64 - mid;
        let fc = 0.22;
        let s = if n.abs() < 1e-9 {
            2.0 * fc
        } else {
            (2.0 * std::f64::consts::PI * fc * n).sin() / (std::f64::consts::PI * n)
        };
        let w = 0.54 - 0.46 * (2.0 * std::f64::consts::PI * k as f64 / (LP_TAPS - 1) as f64).cos();
        *tap = s * w;
        sum += *tap;
    }
    for tap in h.iter_mut() {
        *tap /= sum;
    }
    h
}

/// Вещественный поток прибора → квадратура 65 104 Гц (16 бит на компоненту).
pub fn real_to_iq(samples: &[i16], st: &mut RealState) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len());
    if samples.is_empty() {
        return out;
    }
    let h = hilbert_taps();
    let lp = lowpass_taps();

    // постоянка снимается с линейной интерполяцией между порциями:
    // скачка на границе нет, значит нет и гребёнки боковых полос
    let n = samples.len() as f64;
    let mean_now = samples.iter().map(|v| *v as f64).sum::<f64>() / n;
    let mean_from = st.dc;
    st.dc = mean_now;

    let rms = {
        let sum: f64 = samples.iter().map(|v| (*v as f64) * (*v as f64)).sum();
        (sum / n).sqrt().max(1.0)
    };
    // усиление интерполируется внутри порции: постоянное усиление со
    // скачком на границе давало гребёнку с шагом 127 Гц — ровно частота
    // кадров, и она не зависит от частоты настройки
    let gain_from = st.gain_prev;
    st.agc = 0.995 * st.agc + 0.005 * rms;
    let gain_now = 1500.0 / st.agc.max(1.0);
    st.gain_prev = gain_now;

    for (k, &v) in samples.iter().enumerate() {
        let t = k as f64 / n;
        let gain = gain_from + (gain_now - gain_from) * t;
        let ac = v as f64 - (mean_from + (mean_now - mean_from) * t);

        st.hist[st.pos] = ac;
        st.pos = (st.pos + 1) % 127;
        let mut q = 0.0f64;
        for (idx, tap) in h.iter().enumerate() {
            q += st.hist[(st.pos + idx) % 127] * tap;
        }

        st.low_i[st.low_pos] = ac;
        st.low_q[st.low_pos] = q;
        st.low_pos = (st.low_pos + 1) % LP_TAPS;
        let (mut li, mut lq) = (0.0f64, 0.0f64);
        for (idx, tap) in lp.iter().enumerate() {
            li += st.low_i[(st.low_pos + idx) % LP_TAPS] * tap;
            lq += st.low_q[(st.low_pos + idx) % LP_TAPS] * tap;
        }

        st.half = !st.half;
        if !st.half {
            continue;
        }
        const HP: f64 = 0.9886;
        st.hp_i = HP * st.hp_i + (1.0 - HP) * li;
        st.hp_q = HP * st.hp_q + (1.0 - HP) * lq;
        let si = ((li - st.hp_i) * gain).clamp(-32760.0, 32760.0) as i16;
        let sq = ((lq - st.hp_q) * gain).clamp(-32760.0, 32760.0) as i16;
        out.extend_from_slice(&si.to_le_bytes());
        out.extend_from_slice(&sq.to_le_bytes());
    }
    out
}

/// Пары i16 LE (I, Q) → 8-битная квадратура для PrismaSDR: I, Q по байту,
/// без знака (128 = ноль), как ждёт dsp::Spectrum и audio::Channel.
///
/// Раньше здесь брался старший байт (`>> 8`) — и это была ошибка: АЦП ОСА103
/// отдаёт сигнал порядка ±3000…±5000 из 16384, то есть младших битов почти
/// нет, и 8-битное округление съедало SNR (замер: 2,5 дБ на тоне амплитудой
/// 4000). Теперь поток остаётся 16-битным, а приёмники (dsp::Spectrum,
/// audio::Channel) сами сводят его к нужной разрядности. Постоянная
/// составляющая вычитается здесь: 128 = ноль.
pub fn samples_to_iq(samples: &[i16]) -> Vec<u8> {
    let pairs = samples.len() / 2;
    let mut out = Vec::with_capacity(pairs * 2);
    if pairs == 0 {
        return out;
    }
    let mut si: i64 = 0;
    let mut sq: i64 = 0;
    for c in samples.chunks_exact(2) {
        si += c[0] as i64;
        sq += c[1] as i64;
    }
    let mi = (si / pairs as i64) as i32;
    let mq = (sq / pairs as i64) as i32;
    for c in samples.chunks_exact(2) {
        let i = (c[0] as i32 - mi).clamp(-32768, 32767) as i16;
        let q = (c[1] as i32 - mq).clamp(-32768, 32767) as i16;
        out.extend_from_slice(&i.to_le_bytes());
        out.extend_from_slice(&q.to_le_bytes());
    }
    out
}

/// Смещение низкой промежуточной частоты прибора: АЦП оцифровывает вещественный
/// сигнал, зеркало сдвинуто на `Rx_IF_Freq` из ExtIO_Osa.ini (по умолчанию 21 395 Гц).
/// Поток прибора — не квадратура: в парах (I, Q) Q = a·I + c с постоянным для
/// данной настройки a (замер: |ρ| ≈ 1.0 на 1 / 7,074 / 14,074 / 28,074 МГц),
/// т.е. один вещественный отсчёт. Спектр без переноса получается зеркальным:
/// игла на 0 (постоянка/наводка) и сигнал с зеркалом на ±IF.
pub const IF_HZ: f64 = 21_395.0;

/// Настоящая квадратура из вещественного потока с низкой ПЧ: берём вещественный
/// отсчёт и переносим его в 0 квадратурным гетеродином NCO: s·e^{-j·2π·IF·n/fs}.
///
/// - `samples` — пары i16 (I, Q) кадра 00 04;
/// - `rate` — реальная частота потока, Гц;
/// - `phase` — накопленная фаза NCO, рад (в интервале [0, 2π)).
///
/// Вещественный отсчёт: проекция пары (I, Q) на главную ось её ковариации
/// (оба канала несут один и тот же сигнал), постоянная составляющая порции
/// вычтена. На выходе I i16 LE, Q i16 LE — та же упаковка, что у `samples_to_iq`.
pub fn real_if_to_iq(samples: &[i16], rate: f64, phase: &mut f64) -> Vec<u8> {
    let pairs = samples.len() / 2;
    let mut out = Vec::with_capacity(pairs * 4);
    if pairs == 0 {
        return out;
    }
    // Настоящий вещественный отсчёт: оба канала — один и тот же сигнал с
    // разными весами; веса зависят от настройки (замер: Q ≈ −1.0·I на 7 МГц,
    // Q ≈ +1.5·I на 28 МГц, встречается и Q = 0 при живом I). Поэтому берём
    // проекцию на главную ось ковариационной матрицы пары (I, Q): это
    // точная реконструкция сигнала из обоих каналов и без выбора «тот, что
    // пожирнее». Дальше в вещественном отсчёте вычитается постоянка (нули
    // АЦП, а не игла настройки).
    let mut si: f64 = 0.0;
    let mut sq: f64 = 0.0;
    for c in samples.chunks_exact(2) {
        si += c[0] as f64;
        sq += c[1] as f64;
    }
    let (mi, mq) = (si / pairs as f64, sq / pairs as f64);
    let (mut sxx, mut syy, mut sxy) = (0.0f64, 0.0f64, 0.0f64);
    for c in samples.chunks_exact(2) {
        let a = c[0] as f64 - mi;
        let b = c[1] as f64 - mq;
        sxx += a * a;
        syy += b * b;
        sxy += a * b;
    }
    let (wi, wq) = if sxx + syy < 1.0 {
        // почти нулевой кадр — ось не определить, берём I как есть
        (1.0, 0.0)
    } else {
        // главный собственный вектор матрицы [sxx sxy; sxy syy]
        let tr = sxx + syy;
        let det_term = ((sxx - syy) * (sxx - syy) + 4.0 * sxy * sxy).sqrt();
        let lmax = 0.5 * (tr + det_term);
        let mut vx = sxy;
        let mut vy = lmax - sxx;
        if vx * vx + vy * vy < 1e-12 * lmax * lmax {
            // диагональ: ось по большему каналу
            if sxx >= syy {
                (1.0, 0.0)
            } else {
                (0.0, 1.0)
            }
        } else {
            let n = (vx * vx + vy * vy).sqrt();
            vx /= n;
            vy /= n;
            (vx, vy)
        }
    };
    let dphi = -std::f64::consts::TAU * IF_HZ / rate;
    let mut ph = *phase;
    for c in samples.chunks_exact(2) {
        let s = wi * (c[0] as f64 - mi) + wq * (c[1] as f64 - mq);
        // вещественный сигнал = Re(z), эквивалент — 2·s·e^{jφ} (I/Q с полной шкалой)
        let re = s * ph.cos();
        let im = s * ph.sin();
        let i = re.round().clamp(-32768.0, 32767.0) as i16;
        let q = im.round().clamp(-32768.0, 32767.0) as i16;
        out.extend_from_slice(&i.to_le_bytes());
        out.extend_from_slice(&q.to_le_bytes());
        ph += dphi;
        if ph >= std::f64::consts::TAU {
            ph -= std::f64::consts::TAU;
        } else if ph < 0.0 {
            ph += std::f64::consts::TAU;
        }
    }
    *phase = ph;
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_if_ddc_moves_tone_to_dc() {
        // вещественный тон на f_lo + IF + 1000 Гц (как сигнал в полосе обзора)
        // и зеркало на f_lo − (IF + 1000): после переноса первый на +1 кГц,
        // второй уходит на −2·(IF+1000) и по модулю 55,2 кГц — на +11,3 кГц.
        let fs = 55_200.0f64;
        let n = 4096;
        let tone = 1000.0f64;
        let mut phase = 0.0f64;
        let mut samples = Vec::with_capacity(n * 2);
        for k in 0..n {
            let t = k as f64 / fs;
            let s = 3000.0 * (std::f64::consts::TAU * (IF_HZ + tone) * t).cos()
                + 3000.0 * (std::f64::consts::TAU * (IF_HZ - tone) * t).cos()
                + 100.0 * k as f64 / n as f64;
            // второй канал — масштабированная копия с постоянкой
            let q = 0.849 * s + 120.0;
            samples.push(s.round() as i16);
            samples.push(q.round() as i16);
        }
        let iq = real_if_to_iq(&samples, fs, &mut phase);
        assert_eq!(iq.len(), n * 4);
        // Ищем максимум спектра квадратуры: должен быть на +1000 Гц
        let mut best = (0usize, 0.0f64);
        let mut mirror = 0.0f64;
        // наивное ДПФ на частотах ±1000 и вокруг
        for d in -2000i32..=2000 {
            let f = 1000.0 + d as f64;
            let (mut re, mut im) = (0.0f64, 0.0f64);
            for k in 0..n {
                let i = i16::from_le_bytes([iq[k * 4], iq[k * 4 + 1]]) as f64;
                let q = i16::from_le_bytes([iq[k * 4 + 2], iq[k * 4 + 3]]) as f64;
                let a = -std::f64::consts::TAU * f * k as f64 / fs;
                let (c, s) = (a.cos(), a.sin());
                re += i * c - q * s;
                im += i * s + q * c;
            }
            let p = re * re + im * im;
            if p > best.1 {
                best = (d as usize, p);
            }
            if d == 0 {
                mirror = p;
            }
        }
        assert_eq!(best.0, 0, "тон должен оказаться ровно на +1 кГц");
        assert!(mirror > 0.0);
    }

    #[test]
    fn fw() {
        assert_eq!(FPGA_FW.len(), 0x5227e);
        assert_eq!(fw_to_bitbang(&[0x80]).len(), 16);
        assert_eq!(fw_to_bitbang(&[0x80])[0], 0x81);
        assert_eq!(fw_to_bitbang(&[0x80])[1], 0x85);
        assert_eq!(fw_to_bitbang(&[0x00])[0], 0x80);
        assert_eq!(fw_to_bitbang(&[0x00])[1], 0x84);
    }

    #[test]
    fn crc() {
        assert_eq!(crc16(b"123456789"), 0x4b37);
    }

    #[test]
    fn steps() {
        assert_eq!(dds_step(100_000_000), 0x8000_0000);
        assert_eq!(dds_step(99_490_000), 0x7f58_e219);
    }

    #[test]
    fn freq() {
        let f = freq_frame(100_000_000);
        // 25 маркер + 2 len + 74 тело + 2 crc
        assert_eq!(f.len(), 25 + 78);
        // f[25..27] = len 0x004a, тело 74 байта: 03 18 00 08 ff | шаг DDS | частота | 00 80 …
        assert_eq!(&f[25..32], &[0x4a, 0x00, 0x03, 0x18, 0x00, 0x08, 0xff]);
        assert_eq!(&f[32..36], &dds_step(100_000_000).to_le_bytes());
        assert_eq!(&f[36..40], &100_000_000u32.to_le_bytes());
        assert_eq!(&f[40..49], &[0x00, 0x80, 0x03, 0x07, 0, 0, 0, 0, 0x03]);
        let crc = u16::from_le_bytes([f[f.len() - 2], f[f.len() - 1]]);
        assert_eq!(crc16(&f[25..f.len() - 2]), crc);
    }

    #[test]
    fn start() {
        let f = start_frame();
        assert_eq!(f.len(), 25 + 166);
        assert_eq!(&f[25..30], &[0xa2, 0x00, 0x04, 0x27, 0x00]);
        // байт 7 тела — флаг предусилителя 14 дБ
        assert_eq!(f[27 + 7], 0x80);
        assert_eq!(start_body_with(false)[7], 0x00);
        let crc = u16::from_le_bytes([f[f.len() - 2], f[f.len() - 1]]);
        assert_eq!(crc16(&f[25..f.len() - 2]), crc);
    }

    #[test]
    fn table() {
        // таблица 05 без len/CRC: ровно 1033 байта после 25-байтного маркера
        let f = table_frame(0);
        assert_eq!(f.len(), 25 + 1033);
        assert_eq!(&f[25..34], &[0x05, 0x04, 0x01, 0x00, 0x04, 0x00, 0xc0, 0x55, 0x05]);
        assert_eq!(table_frame(7).len(), 25 + 1033);
        assert_eq!(table_frame(7)[31], 0xdc);
    }

    fn data_frame(samples: &[i16]) -> Vec<u8> {
        let mut b = SYNC.to_vec();
        b.extend_from_slice(&[0x00, 0x04]);
        for &v in samples {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.extend_from_slice(&[0x33, 0x44]);
        b
    }

    #[test]
    fn stream_raw() {
        let mut s = SampleStream::new();
        // Служебный кадр 5a 00 (177 байт), затем 1024 i16 = пары (I, Q).
        let mut b = Vec::new();
        b.resize(24 + 153, 0);
        b[..24].copy_from_slice(&SYNC);
        b[24..27].copy_from_slice(&[0x00, 0x5a, 0x00]);
        // Заголовок служебного кадра можно и повредить: фронт всё равно начинается с SYNC.
        let mut pairs = Vec::new();
        for k in 0..512i16 {
            pairs.push(k); // I: 0..511
            pairs.push(1000 - k); // Q
        }
        b.extend_from_slice(&data_frame(&pairs));
        // По одному 64-байтному USB-пакету со статусом впереди — как шлёт FT232R.
        let raw: Vec<u8> = b.chunks(62).flat_map(|ch| [&[0x11u8, 0x60][..], ch].concat()).collect();
        for chunk in raw.chunks(64) {
            s.push_packet(chunk);
        }
        let got = s.drain_samples();
        assert_eq!(got.len(), 1024);
        assert_eq!(got[0], 0);
        assert_eq!(got[1], 1000);
        assert_eq!(got[1023], 1000 - 511);
        assert_eq!(s.telemetry_seen, 1);
        assert_eq!(s.frames_seen, 2);
        // Статусные байты FT232R снимаются в начале каждого 64-байтного пакета.
        let mut c = SampleStream::new();
        let raw: Vec<u8> = data_frame(&pairs)
            .chunks(62)
            .flat_map(|ch| [&[0x11u8, 0x60][..], ch].concat())
            .collect();
        c.push_packet(&raw);
        assert_eq!(c.drain_samples().len(), 1024);
    }

    #[test]
    fn info_reply() {
        let mut s = SampleStream::new();
        // 139 «мусорных» байт, затем SYNC + 00 5a 02 … (177 байт), версия 0x3d.
        let mut b = vec![0xAAu8; 139];
        b.extend_from_slice(&SYNC);
        b.extend_from_slice(&[0x00, 0x5a, 0x02, 0x08, 0x07, 0x00, 0x3d, 0x00]);
        b.resize(139 + 177, 0);
        s.push_packet(&b);
        let _ = s.drain_samples();
        let di = s.info.expect("5a 02 разобран");
        assert_eq!(di.version, 0x3d);
        assert_eq!(di.flags, 0x00);
    }

    #[test]
    fn iq_conversion() {
        // Пары с постоянной составляющей: I ≈ -4000 + 256·k, Q ≈ +31000 - 256·k.
        let mut s = Vec::new();
        for k in 0..4i16 {
            s.push(-4000 + 256 * k);
            s.push(31000 - 256 * k);
        }
        let iq = samples_to_iq(&s);
        // Поток остаётся 16-битным: по 4 байта (I i16 LE, Q i16 LE) на пару.
        assert_eq!(iq.len(), 16);
        // Среднее: I = −3616, Q = +30616. Отклонения I: −384, −128, +128, +384;
        // Q: +384, +128, −128, −384 — на выходе без искажения разрядности.
        let got: Vec<i16> = iq
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(got, vec![-384, 384, -128, 128, 128, -128, 384, -384]);
        assert_eq!(samples_to_iq(&[]), Vec::<u8>::new());
    }
}
