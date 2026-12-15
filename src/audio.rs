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
    Usb,
    Lsb,
    Cw,
}

impl Mode {
    pub fn from_str(s: &str) -> Mode {
        match s.to_ascii_uppercase().as_str() {
            "AM" => Mode::Am,
            "NFM" => Mode::Nfm,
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
}

impl Channel {
    pub fn new(mode: Mode, offset_hz: f32, sample_rate: f32) -> Self {
        let band = mode.bandwidth();

        // первая ступень: с 2,4 Мвыб/с в 240 кГц, полоса 100 кГц
        let d1 = 10;
        let nyq1 = sample_rate / (2.0 * d1 as f32);
        let c1 = (100_000.0 / nyq1).min(0.9);

        // вторая ступень: с 240 кГц в 48 кГц, полоса канала плюс запас
        let d2 = 5;
        let nyq2 = sample_rate / (2.0 * (d1 * d2) as f32);
        let c2 = ((band * 0.5 + 1000.0) / nyq2).min(0.9);

        Self {
            mode,
            offset_hz,
            nco_step: -2.0 * PI * (offset_hz + mode.carrier_shift()) / sample_rate,
            nco_phase: 0.0,
            stage1_i: Decimator::new(63, c1, d1),
            stage1_q: Decimator::new(63, c1, d1),
            stage2_i: Decimator::new(127, c2, d2),
            stage2_q: Decimator::new(127, c2, d2),
            prev_i: 0.0,
            prev_q: 0.0,
            agc: 1.0,
        }
    }

    pub fn set_offset(&mut self, offset_hz: f32, sample_rate: f32) {
        self.offset_hz = offset_hz;
        self.nco_step = -2.0 * PI * (offset_hz + self.mode.carrier_shift()) / sample_rate;
    }

    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
    }

    /// iq — байты I,Q со знаком. audio — сюда пишется звук.
    pub fn process(&mut self, iq: &[u8], audio: &mut Vec<f32>) {
        for pair in iq.chunks_exact(2) {
            let i = pair[0] as i8 as f32 / 128.0;
            let q = pair[1] as i8 as f32 / 128.0;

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

            let Some(i1) = self.stage1_i.push(mi) else { continue };
            let Some(q1) = self.stage1_q.push(mq) else { continue };

            let Some(i2) = self.stage2_i.push(i1) else { continue };
            let Some(q2) = self.stage2_q.push(q1) else { continue };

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
                Mode::Usb | Mode::Lsb | Mode::Cw => i2,
            };

            // простая АРУ: сглаживаем уровень и держим его около 0,3
            self.agc = self.agc * 0.9995 + sample.abs() * 0.0005;
            let gain = 0.3 / self.agc.max(1e-5);
            audio.push((sample * gain.min(50.0)).clamp(-1.0, 1.0));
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
