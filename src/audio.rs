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
    step: usize,
    phase: usize,
}

impl Decimator {
    fn new(taps: usize, cutoff_norm: f32, step: usize) -> Self {
        let mid = (taps as f32 - 1.0) / 2.0;
        let mut h = Vec::with_capacity(taps);
        let mut sum = 0.0;
        for i in 0..taps {
            let x = i as f32 - mid;
            // sinc с окном Ханна
            let sinc = if x.abs() < 1e-6 {
                2.0 * cutoff_norm
            } else {
                (2.0 * PI * cutoff_norm * x).sin() / (PI * x)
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
            phase: 0,
        }
    }

    fn push(&mut self, x: f32) -> Option<f32> {
        self.hist[self.pos] = x;
        self.pos = (self.pos + 1) % self.hist.len();

        self.phase += 1;
        if self.phase < self.step {
            return None;
        }
        self.phase = 0;

        let mut acc = 0.0;
        let n = self.hist.len();
        for i in 0..n {
            let idx = (self.pos + i) % n;
            acc += self.hist[idx] * self.taps[n - 1 - i];
        }
        Some(acc)
    }
}

/// Во сколько раз делить поток, чтобы получить ровно 48 кГц.
/// Частота дискретизации бывает разной: свисток может не держать 2,4 Мвыб/с,
/// и тогда сервер опускается на ступень ниже.
fn decimation_plan(rate: f32) -> (usize, usize) {
    let factor = (rate / 48_000.0).round().max(4.0) as usize;
    // ищем делитель, близкий к корню: так фильтры выходят дешевле
    let mut best = (4usize, (factor / 4).max(1));
    let mut d = 2usize;
    while d * d <= factor {
        if factor % d == 0 {
            best = (d, factor / d);
        }
        d += 1;
    }
    best
}

pub struct Channel {
    mode: Mode,
    offset_hz: f32,
    nco_step: f32,
    nco_phase: f32,

    // две ступени: 2,4 Мвыб/с → 240 кГц → 48 кГц
    stage1_i: Decimator,
    stage1_q: Decimator,
    stage2_i: Decimator,
    stage2_q: Decimator,

    prev_i: f32,
    prev_q: f32,
    agc: f32,
    deemp: f32,
    deemp_k: f32,
    /// полоса пропускания относительно настройки, Гц
    lower_hz: f32,
    upper_hz: f32,
    rate: f32,
}

impl Channel {
    pub fn new(mode: Mode, offset_hz: f32, sample_rate: f32) -> Self {
        let band = mode.bandwidth();
        let (d1, d2) = decimation_plan(sample_rate);

        // Полосы фильтров: первая ступень режет по своей новой частоте,
        // вторая — по полосе канала.
        let cut1 = if mode == Mode::Wfm { 110_000.0 } else { 40_000.0 };
        let cut2 = if mode == Mode::Wfm { 16_000.0 } else { band * 0.5 + 1000.0 };

        let nyq1 = sample_rate / (2.0 * d1 as f32);
        let c1 = (cut1 / nyq1).min(0.92);

        let nyq2 = sample_rate / (2.0 * (d1 * d2) as f32);
        let c2 = (cut2 / nyq2).min(0.92);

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
            prev_i: 0.0,
            prev_q: 0.0,
            agc: 1.0,
            deemp: 0.0,
            // постоянная времени 50 мкс, шаг 1/48000
            deemp_k: 1.0 / (48_000.0 * 50e-6 + 1.0),
            lower_hz: -band / 2.0,
            upper_hz: band / 2.0,
            rate: sample_rate,
        }
    }

    pub fn set_offset(&mut self, offset_hz: f32, sample_rate: f32) {
        self.offset_hz = offset_hz;
        let center = offset_hz + (self.lower_hz + self.upper_hz) / 2.0;
        self.nco_step = -2.0 * PI * center / sample_rate;
    }

    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
    }

    /// Полоса пропускания: нижняя и верхняя границы относительно настройки,
    /// и крутизна спада в отводах фильтра (чем больше, тем круче).
    pub fn set_passband(&mut self, lower_hz: f32, upper_hz: f32, taps: usize) {
        let lower = lower_hz.min(upper_hz - 200.0).max(-self.rate / 2.0);
        let upper = upper_hz.max(lower + 200.0).min(self.rate / 2.0);
        self.lower_hz = lower;
        self.upper_hz = upper;

        // сигнал переносим так, чтобы середина полосы легла на нулевую частоту
        let center = self.offset_hz + (lower + upper) / 2.0;
        self.nco_step = -2.0 * PI * center / self.rate;

        // вторая ступень режет по половине ширины полосы
        let half = ((upper - lower) / 2.0).max(200.0);
        let nyq2 = self.rate / (2.0 * self.stage1_step() as f32 * self.stage2_step() as f32);
        let c2 = (half / nyq2).min(0.92);
        self.stage2_i = Decimator::new(taps.max(31), c2, self.stage2_step());
        self.stage2_q = Decimator::new(taps.max(31), c2, self.stage2_step());
    }

    fn stage1_step(&self) -> usize {
        self.stage1_i.step
    }

    fn stage2_step(&self) -> usize {
        self.stage2_i.step
    }

    /// iq — байты I,Q со знаком. audio — сюда пишется звук.
    pub fn process(&mut self, iq: &[u8], audio: &mut Vec<f32>) {
        for pair in iq.chunks_exact(2) {
            // RTL-SDR отдаёт беззнаковые отсчёты со смещением 127,5:
            // читать их как знаковые нельзя, получится мусор вместо сигнала
            let i = (pair[0] as f32 - 127.5) / 128.0;
            let q = (pair[1] as f32 - 127.5) / 128.0;

            // перенос на нулевую частоту
            let (s, c) = self.nco_phase.sin_cos();
            self.nco_phase += self.nco_step;
            if self.nco_phase > PI {
                self.nco_phase -= 2.0 * PI;
            } else if self.nco_phase < -PI {
                self.nco_phase += 2.0 * PI;
            }
            let mi = i * c - q * s;
            let mq = i * s + q * c;

            // оба фильтра обязаны получить каждый отсчёт: ранний выход по I
            // съедал четыре отсчёта из пяти в Q
            let i1 = self.stage1_i.push(mi);
            let q1 = self.stage1_q.push(mq);
            let (Some(i1), Some(q1)) = (i1, q1) else { continue };

            let i2 = self.stage2_i.push(i1);
            let q2 = self.stage2_q.push(q1);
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

            // АРУ нужна только амплитудным видам: у ЧМ дискриминатор уже
            // нормирован, и подтягивать там нечего — только шум раздувается.
            let gain = if matches!(self.mode, Mode::Am | Mode::Usb | Mode::Lsb | Mode::Cw) {
                self.agc = self.agc * 0.9995 + sample.abs() * 0.0005;
                (0.3 / self.agc.max(1e-5)).min(20.0)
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
