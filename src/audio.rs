//! Канал приёма: перенос частоты, фильтрация, децимация, демодуляция.
//!
//! Вход — поток IQ с приёмника (2,4 Мвыб/с). Выход — звук 48 кГц, моно.
//! Децимация в две ступени: иначе один фильтр пришлось бы делать в сотни
//! отводов и всё равно с большими искажениями.

use std::f32::consts::PI;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Mode {
    Am,
    Nfm,
    Wfm,
    Usb,
    Lsb,
    Cw,
}

impl Mode {
    pub fn from_str(s: &str) -> Mode {
        match s.to_ascii_uppercase().as_str() {
            "AM" => Mode::Am,
            "NFM" => Mode::Nfm,
            "WFM" => Mode::Wfm,
            "LSB" => Mode::Lsb,
            "CW" => Mode::Cw,
            _ => Mode::Usb,
        }
    }

    /// Куда ставить опору относительно частоты настройки.
    fn carrier_shift(self) -> f32 {
        match self {
            Mode::Usb => 1500.0,
            Mode::Lsb => -1500.0,
            _ => 0.0,
        }
    }

    /// Полоса пропускания канала, Гц.
    fn bandwidth(self) -> f32 {
        match self {
            Mode::Am => 6000.0,
            Mode::Nfm => 9000.0,
            // вещательный ФМ: полоса 200 кГц на канал
            Mode::Wfm => 200_000.0,
            Mode::Usb | Mode::Lsb => 2400.0,
            Mode::Cw => 500.0,
        }
    }
}

/// Фильтр с децимацией: КИХ на окне Ханна.
struct Decimator {
    taps: Vec<f32>,
    hist: Vec<f32>,
    pos: usize,
    /// целый шаг децимации (входных отсчётов на выход)
    step: usize,
    /// дробный шаг: средний интервал входа на выход (55 200 → 48 000 = 1,15).
    /// Выход берём на входе, когда накопилась фаза >= step; дробь переносится
    /// в следующий интервал, в среднем выходит ровно 48 кГц. Полоса фильтра
    /// при этом режется по ~0,4 от выхода (≈ 19 кГц), а не по 24 кГц:
    /// без этого всё выше 24 кГц складывается в бин-складки звука.
    step_f: f32,
    /// накопленная фаза в единицах входных отсчётов (0..step_f)
    phase: f32,
}

impl Decimator {
    fn new(taps: usize, cutoff_norm: f32, step_f: f32) -> Self {
        let frac = (step_f - step_f.round()).abs() > 1e-2;
        let step = step_f.round().max(1.0) as usize;
        // дробный шаг: фильтр режет по 0,4 от шага, чтобы не было складок
        let cut = if frac { cutoff_norm.min(0.4 / step_f) } else { cutoff_norm };
        let taps = if frac { taps.max(127) } else { taps };
        let mid = (taps as f32 - 1.0) / 2.0;
        let mut h = Vec::with_capacity(taps);
        let mut sum = 0.0;
        for i in 0..taps {
            let x = i as f32 - mid;
            // sinc с окном Ханна
            let sinc = if x.abs() < 1e-6 {
                2.0 * cut
            } else {
                (2.0 * PI * cut * x).sin() / (PI * x)
            };
            let w = 0.5 - 0.5 * (2.0 * PI * i as f32 / (taps as f32 - 1.0)).cos();
            let v = sinc * w;
            sum += v;
            h.push(v);
        }
        // единичное усиление на постоянном токе
        for v in h.iter_mut() {
            *v /= sum;
        }
        Self {
            taps: h,
            hist: vec![0.0; taps],
            pos: 0,
            step,
            step_f: if frac { step_f } else { step as f32 },
            phase: 0.0,
        }
    }

    fn push(&mut self, x: f32) -> Option<f32> {
        self.hist[self.pos] = x;
        self.pos = (self.pos + 1) % self.hist.len();

        self.phase += 1.0;
        if self.phase < self.step_f {
            return None;
        }
        // дробный шаг: вычитаем step_f (перенос дроби в следующий интервал),
        // целый — просто сброс фазы
        self.phase -= self.step_f;

        let mut acc = 0.0;
        let n = self.hist.len();
        for i in 0..n {
            let idx = (self.pos + i) % n;
            acc += self.hist[idx] * self.taps[n - 1 - i];
        }
        Some(acc)
    }
}

/// Ступени деления до 48 кГц: ставка приёма бывает ниже 2,4 Мвыб/с
/// (у ОСА103 поток ~55,2 квыб/с).
///
/// Для «лестничных» ставок (кратных 48 кГц или почти: 2,4 Мвыб/с, 1,024 и т.п.)
/// раскладываем округлённый коэффициент на целые множители, как раньше: 50 → (5, 10).
/// Для потоков вроде 55,2 квыб/с коэффициент не целый — возвращаем дробные
/// шаги (1, 55,2/48 = 1,15), и обе ступени считают КИХ с дробным выводом.
fn decimation_plan(rate: f32) -> (f32, f32) {
    let factor = rate / 48_000.0;
    // ставка почти звуковая (ОСА103: 55,2–56,5 квыб/с): шаг 1,15…1,18.
    // Ставим шаг на первую ступень, а вторая — без деления (1,0) и с
    // полосой на её входе (24 кГц), как у 2,4 Мвыб/с → 240 кГц → 48 кГц.
    // Раньше дробный шаг стоял во ВТОРОЙ ступени, и cut2 считался от
    // полосы канала (~2,2 кГц на 48 кГц) — без фильтра-антиалиасинга
    // выше 24 кГц, и верхняя часть потока ОСА сваливалась в звук (дребезг).
    if factor <= 4.0 {
        return (factor.max(1.0), 1.0);
    }
    let n = factor.round();
    if (factor - n).abs() <= 0.01 {
        let n = n as usize;
        // ищем делитель, близкий к корню: так фильтры выходят дешевле
        let mut best = (4usize, (n / 4).max(1));
        let mut d = 2usize;
        while d * d <= n {
            if n % d == 0 {
                best = (d, n / d);
            }
            d += 1;
        }
        return (best.0 as f32, best.1 as f32);
    }
    // произвольная (дробная) ставка: первая ступень — до ~4–16×, остальное
    // (тоже дробное) — вторая
    let s1: f32 = (factor.sqrt().ceil()).clamp(2.0, 16.0);
    (s1, factor / s1)
}

pub struct Channel {
    mode: Mode,
    offset_hz: f32,
    nco_step: f32,
    nco_phase: f32,

    // две ступени: например 2,4 Мвыб/с → 240 кГц → 48 кГц
    stage1_i: Decimator,
    stage1_q: Decimator,
    stage2_i: Decimator,
    stage2_q: Decimator,
    /// средний шаг первой и второй ступени
    d1: f32,
    d2: f32,
    /// нормализованная полоса первой ступени (для пересборки под новую ставку)
    c1: f32,
    /// полоса первой ступени, Гц
    cut1: f32,

    prev_i: f32,
    prev_q: f32,
    agc: f32,
    deemp: f32,
    deemp_k: f32,
    /// полоса пропускания относительно настройки, Гц
    lower_hz: f32,
    upper_hz: f32,
    rate: f32,
    /// входная квадратура 16-битная (ОСА103), а не 8-битная (RTL-SDR)
    iq16: bool,
}

impl Channel {
    pub fn new(mode: Mode, offset_hz: f32, sample_rate: f32) -> Self {
        let band = mode.bandwidth();
        let (d1, d2) = decimation_plan(sample_rate);

        // Полосы фильтров: первая ступень — антиалиасинг для своей новой
        // частоты (для 2,4 МГц → 240 кГц это 40 кГц при Найквисте 120 кГц),
        // вторая — по полосе канала. Если ступень не прореживает (шаг 1,0),
        // у неё полоса на её же Найквисте: у ОСА103 (55–56 квыб/с) вторая
        // ступень — просто Найквист-фильтр 24 кГц, а не «сразу по полосе
        // канала», иначе верх 24…28 кГц потока сваливался в звук.
        let cut1 = if mode == Mode::Wfm { 110_000.0 } else { 40_000.0 };
        let cut2 = if mode == Mode::Wfm { 16_000.0 } else { band * 0.5 + 1000.0 };

        let nyq1 = sample_rate / (2.0 * d1);
        let c1 = if d1 <= 1.0 { 0.5 } else { (cut1 / nyq1).min(0.92) };

        let nyq2 = sample_rate / (2.0 * (d1 * d2));
        let c2 = if d2 <= 1.0 { (24_000.0 / nyq2).min(0.5) } else { (cut2 / nyq2).min(0.92) };

        Self {
            mode,
            offset_hz,
            nco_step: -2.0 * PI
                * (offset_hz + (band / 2.0 + (-band / 2.0)) / 2.0 + mode.carrier_shift())
                / sample_rate,
            nco_phase: 0.0,
            stage1_i: Decimator::new(63, c1, d1),
            stage1_q: Decimator::new(63, c1, d1),
            stage2_i: Decimator::new(127, c2, d2),
            stage2_q: Decimator::new(127, c2, d2),
            d1,
            d2,
            c1,
            cut1,
            prev_i: 0.0,
            prev_q: 0.0,
            agc: 1.0,
            deemp: 0.0,
            // постоянная времени 50 мкс, шаг 1/48000
            deemp_k: 1.0 / (48_000.0 * 50e-6 + 1.0),
            lower_hz: -band / 2.0,
            upper_hz: band / 2.0,
            rate: sample_rate,
            iq16: false,
        }
    }

    pub fn set_offset(&mut self, offset_hz: f32, sample_rate: f32) {
        self.offset_hz = offset_hz;
        self.set_sample_rate(sample_rate);
    }

    /// Пересчитать канал под реальную частоту потока, не сбрасывая фильтры.
    /// У ОСА103 ставка плавает на ходу: цифры идут по USB целыми кадрами
    /// (1024 пары = 18,4 мс), и их приход меняется от 54 000 до 56 000 в/с
    /// в зависимости от загрузки шины. Если не следить, шкала панорамы
    /// врёт на %%, а звук то отстаёт, то догоняет (дребезг). Шаги децимации
    /// при такой точности не меняются — только частоты гетеродинов.
    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        if (sample_rate - self.rate).abs() < 0.5 {
            return;
        }
        self.rate = sample_rate;
        let (d1, d2) = decimation_plan(sample_rate);
        // плавное изменение ставки: ступени остаются, перестраиваем только
        // гетеродин (мгновенная пересборка фильтров на каждом шаге рвала бы звук)
        self.d1 = d1;
        self.d2 = d2;
        self.set_nco();
    }

    /// Мгновенная пересборка ступеней (при скачке ставки, например после старта).
    pub fn rebuild_stages(&mut self, sample_rate: f32) {
        self.rate = sample_rate;
        let (d1, d2) = decimation_plan(sample_rate);
        self.d1 = d1;
        self.d2 = d2;
        self.stage1_i = Decimator::new(63, self.c1, d1);
        self.stage1_q = Decimator::new(63, self.c1, d1);
        let nyq2 = self.rate / (2.0 * d1 * d2);
        let band = self.mode.bandwidth();
        let cut2 = if self.mode == Mode::Wfm { 16_000.0 } else { band * 0.5 + 1000.0 };
        let c2 = if d2 <= 1.0 {
            (24_000.0 / nyq2).min(0.5)
        } else {
            (cut2 / nyq2).min(0.92)
        };
        self.stage2_i = Decimator::new(127, c2, d2);
        self.stage2_q = Decimator::new(127, c2, d2);
        self.set_nco();
    }

    /// Гетеродин второй ступени: частота задана от входа канала (потока
    /// приёмника), а переносим уже выход первой ступени, частота которой
    /// rate / d1. Шаг на входе был бы неверным при d1 != 1.
    fn set_nco(&mut self) {
        let center = self.offset_hz + (self.lower_hz + self.upper_hz) / 2.0;
        let fs1 = self.rate / self.d1.max(1e-3);
        self.nco_step = -2.0 * PI * center / fs1;
    }

    /// Полоса пропускания: нижняя и верхняя границы относительно настройки,
    /// и крутизна спада в отводах фильтра (чем больше, тем круче).
    pub fn set_passband(&mut self, lower_hz: f32, upper_hz: f32, taps: usize) {
        let lower = lower_hz.min(upper_hz - 200.0).max(-self.rate / 2.0);
        let upper = upper_hz.max(lower + 200.0).min(self.rate / 2.0);
        self.lower_hz = lower;
        self.upper_hz = upper;

        // сигнал переносим так, чтобы середина полосы легла на нулевую частоту
        self.set_nco();

        // вторая ступень режет по половине ширины полосы; если она не
        // прореживает (ступень 1,0, поток ~55 кГц), остаётся Найквист 24 кГц
        let half = ((upper - lower) / 2.0).max(200.0);
        let nyq2 = self.rate / (2.0 * self.stage1_step() * self.stage2_step());
        // вторая ступень не прореживает (ОСА103, ~65 квыб/с → 48 к): КИХ
        // первой ступени к этому моменту уже снял всё выше ~24 кГц, и
        // ступень на 1,0 с полосой 24 кГц была бы пропускным решётом —
        // полоса канала не вырезалась вовсе. Полоса фильтра — fringe по
        // каждую сторону от середины (срез sinc — по 2·cut от нуля),
        // и отводов должно хватить на узкой полосе (переход ~ 3,3/отводов).
        let fringe = (28_000.0 / taps as f32).clamp(200.0, 1000.0);
        let c2 = if self.stage2_step() <= 1.0 {
            ((half + fringe) / (2.0 * nyq2)).clamp(0.005, 0.5)
        } else {
            (half / nyq2).min(0.92)
        };
        let taps = if self.stage2_step() <= 1.0 { taps.max(255) } else { taps.max(31) };
        self.stage2_i = Decimator::new(taps, c2, self.stage2_step());
        self.stage2_q = Decimator::new(taps, c2, self.stage2_step());
    }

    fn stage1_step(&self) -> f32 {
        self.d1
    }

    fn stage2_step(&self) -> f32 {
        self.d2
    }

    /// Ширина входного потока: `true` — 16-бит i16 LE (ОСА103), `false` —
    /// 8-бит без знака со смещением 127,5 (RTL-SDR). По длине буфера ширину
    /// не угадать (квадратура У ОСА103 — 2 пары по 4 байта), так что её
    /// задаёт приёмник.
    pub fn set_iq16(&mut self, iq16: bool) {
        self.iq16 = iq16;
    }

    pub fn process(&mut self, iq: &[u8], audio: &mut Vec<f32>) {
        let width = if self.iq16 { 4 } else { 2 };
        for pair in iq.chunks_exact(width) {
            let (i, q) = if self.iq16 {
                // ОСА103: i16 LE, знаковая квадратура ±32768
                (
                    i16::from_le_bytes([pair[0], pair[1]]) as f32 / 32768.0,
                    i16::from_le_bytes([pair[2], pair[3]]) as f32 / 32768.0,
                )
            } else {
                // RTL-SDR отдаёт беззнаковые отсчёты со смещением 127,5:
                // читать их как знаковые нельзя, получится мусор вместо сигнала
                ((pair[0] as f32 - 127.5) / 128.0, (pair[1] as f32 - 127.5) / 128.0)
            };

            // первая ступень — на входной частоте: антиалиасинг и децимация
            // (2,4 Мвыб/с → 240 кГц, а у ОСА103 55,2 квыб/с → те же ~48 кГц)
            let i1 = self.stage1_i.push(i);
            let q1 = self.stage1_q.push(q);
            let (Some(i1), Some(q1)) = (i1, q1) else { continue };

            // перенос на нулевую частоту: шаг гетеродина рассчитан на частоту
            // выхода первой ступени (rate / d1), там и применяем
            let (s, c) = self.nco_phase.sin_cos();
            self.nco_phase += self.nco_step;
            if self.nco_phase > PI {
                self.nco_phase -= 2.0 * PI;
            } else if self.nco_phase < -PI {
                self.nco_phase += 2.0 * PI;
            }
            let mi = i1 * c - q1 * s;
            let mq = i1 * s + q1 * c;

            let i2 = self.stage2_i.push(mi);
            let q2 = self.stage2_q.push(mq);
            let (Some(i2), Some(q2)) = (i2, q2) else { continue };

            let sample = match self.mode {
                Mode::Am => {
                    let mag = (i2 * i2 + q2 * q2).sqrt();
                    mag - 0.15
                }
                Mode::Nfm => {
                    let cross = i2 * self.prev_q - q2 * self.prev_i;
                    let dot = i2 * self.prev_i + q2 * self.prev_q;
                    self.prev_i = i2;
                    self.prev_q = q2;
                    cross.atan2(dot) / PI
                }
                Mode::Wfm => {
                    let cross = i2 * self.prev_q - q2 * self.prev_i;
                    let dot = i2 * self.prev_i + q2 * self.prev_q;
                    self.prev_i = i2;
                    self.prev_q = q2;
                    let raw = cross.atan2(dot) / PI;
                    // без деэмфазиса вещательный ФМ звучит как шипящий писк
                    self.deemp += self.deemp_k * (raw - self.deemp);
                    self.deemp
                }
                Mode::Usb | Mode::Lsb | Mode::Cw => i2,
            };

            // АРУ: у ОСА нет управляемого усиления по ВЧ, а сигнал часто
            // приходит на десятки дБ ниже полной шкалы — подтягиваем к
            // целевому уровню с запасом до 300 (≈50 дБ).
            let gain = if matches!(self.mode, Mode::Am | Mode::Usb | Mode::Lsb | Mode::Cw) {
                // медленная атака (около 60 мс) и мягкий потолок: быстрая
                // АРУ на сильном сигнале качала усиление и давала «резонанс»
                self.agc = self.agc * 0.9995 + sample.abs() * 0.0005;
                // Слабые станции на ОСА приходят около −90 дБ от полной шкалы,
                // поэтому потолок усиления должен быть высоким, иначе станция
                // просто не слышна. Ограничитель дальше не даст перегруза.
                (0.18 / self.agc.max(1e-6)).clamp(1.0, 2000.0)
            } else {
                1.0
            };
            audio.push((sample * gain).clamp(-1.0, 1.0));
        }
    }
}

/// Заголовок звукового кадра: тип, частота настройки, число отсчётов.
pub fn pack_audio(tune_hz: u32, samples: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + samples.len() * 2);
    out.push(0x02);
    out.extend_from_slice(&tune_hz.to_le_bytes());
    out.extend_from_slice(&(samples.len() as u16).to_le_bytes());
    out.push(0);
    for &s in samples {
        let v = (s * 30000.0).clamp(-32767.0, 32767.0) as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Амплитуда синуса заданной частоты в звуке — фильтр Гёцеля.
    fn tone_level(audio: &[f32], rate: f32, freq: f32) -> f32 {
        let w = 2.0 * PI * freq / rate;
        let coeff = 2.0 * w.cos();
        let (mut s1, mut s2) = (0.0f32, 0.0f32);
        for &x in audio {
            let s0 = x + coeff * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0).sqrt() / audio.len() as f32
    }

    fn to_bytes(iq: &[(f32, f32)]) -> Vec<u8> {
        let mut out = Vec::with_capacity(iq.len() * 2);
        for &(i, q) in iq {
            out.push((((i * 127.0) as i32).clamp(-128, 127) + 128) as u8);
            out.push((((q * 127.0) as i32).clamp(-128, 127) + 128) as u8);
        }
        out
    }

    /// Поток ОСА103: 16-битный и не кратен 48 кГц (55,2 → 48 = 1,15).
    /// Проверяем: ровно ~48 000 отсчётов/с, нет провалов (раньше выходы
    /// терялись на нецелом шаге), тон 1 кГц чистый.
    /// Дробный шаг: всё выше 24 кГц (складка) должно тихо уходить, а не
    /// попадать в звук. Тон 27,6 кГц при 55,2 кГц складывается на тех же
    /// 27,6 → в 48 кГц даёт 24−(27,6−24)=20,4 кГц. Без полосы среза по 0,4
    /// выхода он был бы в звуке со сравнимой с тоном 1 кГц громкостью.
    /// ОСА103 на 65104 Гц, смещение настройки −15 кГц, USB, полоса 0,3…3 кГц.
    /// Гетеродин канала уводит −2 кГц потока в −14,05 кГц, дробная ступень
    /// 65104→48000 складывает это в 0,63 кГц; без фильтра полосы на второй
    /// ступени (шаг 1,0) тон вне полосы гремел бы в звуке почти как в полосе.
    #[test]
    fn osa_65104_narrow_passband_filters_out_of_band_tone() {
        let rate = 65_104.0f32;
        let n = (rate * 2.0) as usize;
        let mut iq = Vec::with_capacity(n * 4);
        for k in 0..n {
            let t = k as f32 / rate;
            let f = -2_000.0f32;
            let re = (2.0 * PI * f * t).cos() * 0.5 * 32768.0;
            let im = (2.0 * PI * f * t).sin() * 0.5 * 32768.0;
            iq.extend_from_slice(&(re as i16).to_le_bytes());
            iq.extend_from_slice(&(im as i16).to_le_bytes());
        }
        let mut ch = Channel::new(Mode::Usb, -15_000.0, rate);
        ch.set_iq16(true);
        ch.set_passband(300.0, 3000.0, 127);
        let mut audio = Vec::new();
        ch.process(&iq, &mut audio);
        let audio = &audio[audio.len() / 2..];
        let k = 48_000.0 / rate;
        let fold = 14_050.0 * (1.0 - k);
        let leak = tone_level(audio, 48_000.0, fold)
            .max(tone_level(audio, 48_000.0, 24_000.0 - fold));
        let rms = (audio.iter().map(|x| x * x).sum::<f32>() / audio.len() as f32).sqrt();
        assert!(leak < 0.002, "тон вне полосы не подавлен: {leak} (СКО {rms})");
    }

    #[test]
    fn osa_55200_rejects_aliasing_tone() {
        let rate = 55_200.0f32;
        let n = (rate * 2.0) as usize;
        let f_tone = 1_000.0f32;
        let f_alias = 27_600.0f32;
        let mut iq = Vec::with_capacity(n * 4);
        for i in 0..n {
            let t = i as f32 / rate;
            let re = ((2.0 * PI * f_tone * t).cos() + (2.0 * PI * f_alias * t).cos()) * 0.25 * 32768.0;
            let im = ((2.0 * PI * f_tone * t).sin() + (2.0 * PI * f_alias * t).sin()) * 0.25 * 32768.0;
            iq.extend_from_slice(&(re as i16).to_le_bytes());
            iq.extend_from_slice(&(im as i16).to_le_bytes());
        }
        let mut ch = Channel::new(Mode::Am, 0.0, rate);
        ch.set_iq16(true);
        let mut audio = Vec::new();
        ch.process(&iq, &mut audio);
        let audio = &audio[audio.len() / 2..];
        let leak = tone_level(audio, 48_000.0, 20_400.0);
        let pass = tone_level(audio, 48_000.0, f_tone);
        assert!(pass > leak * 4.0, "складка не подавлена: {leak} против {pass}");
    }

    #[test]
    fn osa_55200_resampled_to_48k_without_drops() {
        let rate = 55_200.0f32;
        let n = (rate * 3.0) as usize; // 3 с
        let mut iq = Vec::with_capacity(n * 4);
        let mut phase = 0.0f32;
        let f_tone = 1_500.0f32;
        let deviation = 3_000.0f32;
        for i in 0..n {
            let t = i as f32 / rate;
            // ЧМ-тон 1,5 кГц, девиация 3 кГц, амплитуда 0.3
            phase += 2.0 * PI * deviation * (2.0 * PI * f_tone * t).sin() / rate;
            let re = (phase.cos() * 0.3 * 32768.0) as i16;
            let im = (phase.sin() * 0.3 * 32768.0) as i16;
            iq.extend_from_slice(&re.to_le_bytes());
            iq.extend_from_slice(&im.to_le_bytes());
        }
        let mut ch = Channel::new(Mode::Nfm, 0.0, rate);
        ch.set_iq16(true);
        let mut audio = Vec::new();
        // подаём порциями, как приходят кадры USB: по 1536 пар
        for chunk in iq.chunks(1536 * 4) {
            ch.process(chunk, &mut audio);
        }
        let ratio = audio.len() as f32 / n as f32;
        assert!((ratio - 48_000.0 / rate).abs() < 2e-3, "выход {} на {} входных: {}", audio.len(), n, ratio);
        // нет длинных провалов: подряд идущих нулей не больше десятка
        let mut run = 0usize;
        let mut max_run = 0usize;
        for &s in &audio[3000..] {
            if s == 0.0 { run += 1; max_run = max_run.max(run); } else { run = 0; }
        }
        assert!(max_run < 32, "провалы в звуке: подряд {} нулей", max_run);
        let audio = &audio[audio.len() / 2..];
        let want = tone_level(audio, 48_000.0, f_tone);
        let other = tone_level(audio, 48_000.0, 6000.0);
        assert!(want > other * 3.0, "тон не выделяется: {want} против {other}");
        assert!(want > 0.05, "тон слишком слабый: {want}");
    }

    #[test]
    fn wfm_demodulates_tone() {
        let rate = 2_400_000.0f32;
        let audio_freq = 1000.0f32;
        let deviation = 60_000.0f32;
        let n = (rate * 0.5) as usize;

        let mut phase = 0.0f32;
        let mut iq = Vec::with_capacity(n);
        for i in 0..n {
            let t = i as f32 / rate;
            phase += 2.0 * PI * (audio_freq * t).sin() * deviation / rate;
            iq.push((phase.cos() * 0.8, phase.sin() * 0.8));
        }

        let mut ch = Channel::new(Mode::Wfm, 0.0, rate);
        let mut audio = Vec::new();
        ch.process(&to_bytes(&iq), &mut audio);

        assert!(audio.len() > 20_000, "звука слишком мало: {}", audio.len());
        let audio = &audio[audio.len() / 2..];
        let want = tone_level(audio, 48_000.0, audio_freq);
        let other = tone_level(audio, 48_000.0, 7000.0);
        assert!(want > other * 3.0, "тон не выделяется: {want} против {other}");
        assert!(want > 1e-3, "тон слишком слабый: {want}");
    }

    #[test]
    fn nfm_demodulates_tone() {
        let rate = 2_400_000.0f32;
        let audio_freq = 1500.0f32;
        let deviation = 3_000.0f32;
        let n = (rate * 0.5) as usize;

        let mut phase = 0.0f32;
        let mut iq = Vec::with_capacity(n);
        for i in 0..n {
            let t = i as f32 / rate;
            phase += 2.0 * PI * (audio_freq * t).sin() * deviation / rate;
            iq.push((phase.cos() * 0.8, phase.sin() * 0.8));
        }

        let mut ch = Channel::new(Mode::Nfm, 0.0, rate);
        let mut audio = Vec::new();
        ch.process(&to_bytes(&iq), &mut audio);
        let audio = &audio[audio.len() / 2..];

        let want = tone_level(audio, 48_000.0, audio_freq);
        let other = tone_level(audio, 48_000.0, 9000.0);
        assert!(want > other * 3.0, "тон не выделяется: {want} против {other}");
    }

    #[test]
    fn am_demodulates_tone() {
        let rate = 2_400_000.0f32;
        let audio_freq = 800.0f32;
        let n = (rate * 0.3) as usize;

        let mut iq = Vec::with_capacity(n);
        for i in 0..n {
            let t = i as f32 / rate;
            let env = 0.5 + 0.45 * (2.0 * PI * audio_freq * t).sin();
            let carrier = 2.0 * PI * 15_000.0 * t;
            iq.push((env * carrier.cos(), env * carrier.sin()));
        }

        let mut ch = Channel::new(Mode::Am, 15_000.0, rate);
        let mut audio = Vec::new();
        ch.process(&to_bytes(&iq), &mut audio);
        let audio = &audio[audio.len() / 2..];

        let want = tone_level(audio, 48_000.0, audio_freq);
        let other = tone_level(audio, 48_000.0, 6000.0);
        assert!(want > other * 3.0, "тон не выделяется: {want} против {other}");
    }
}
