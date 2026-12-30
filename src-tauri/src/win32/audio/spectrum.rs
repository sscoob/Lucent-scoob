//! One Hann-windowed FFT per display sample. Pack left and right into the real and
//! imaginary parts. Summing mirror-bin powers preserves even opposite-phase stereo.
use std::f32::consts::TAU;

pub(super) const BANDS: usize = 20;
type Bands = [f32; BANDS];
type Pair = (f32, f32);

pub(super) struct Analyzer {
    samples: Vec<Pair>,
    cursor: usize,
    silent_samples: usize,
    window: Vec<f32>,
    roots: Vec<Pair>,
    fft: Vec<Pair>,
    bins: Vec<(usize, f32, f32)>,
}

impl Analyzer {
    pub(super) fn new(rate: u32) -> Self {
        // ~43 ms at 48 kHz. Keep bass resolution on high-rate devices too.
        let n = ((rate / 24) as usize).next_power_of_two().max(1024);
        let angle = |i: usize| TAU * i as f32 / n as f32;
        let mut bins = Vec::new();
        for i in 1..n / 2 {
            let hz = i as f32 * rate as f32 / n as f32;
            if hz > 14000.0 {
                break;
            }
            let band = ((hz / 40.0).ln() / (13000.0_f32 / 40.0).ln()).clamp(0.0, 1.0) * (BANDS - 1) as f32;
            // Moderate high-frequency tilt offsets the drop in power on typical mixes.
            let weight = (hz / 100.0).powf(0.58).max(0.8);
            bins.push((band as usize, band.fract(), weight));
        }
        Self {
            samples: vec![(0.0, 0.0); n],
            cursor: 0,
            silent_samples: n,
            window: (0..n).map(|i| 0.5 - 0.5 * angle(i).cos()).collect(),
            roots: (0..n / 2).map(|i| (-angle(i)).sin_cos()).collect(),
            fft: vec![(0.0, 0.0); n],
            bins,
        }
    }

    pub(super) fn push(&mut self, frame: Pair) {
        self.samples[self.cursor] = frame;
        self.cursor = (self.cursor + 1) & (self.samples.len() - 1);
        if frame.0 != 0.0 || frame.1 != 0.0 {
            self.silent_samples = 0;
        } else {
            self.silent_samples = (self.silent_samples + 1).min(self.samples.len());
        }
    }

    pub(super) fn clear(&mut self) {
        let n = self.samples.len();
        if self.silent_samples < n {
            self.samples.fill((0., 0.));
            self.silent_samples = n;
        }
        self.cursor = 0;
    }

    pub(super) fn silence(&mut self, count: usize) {
        let n = self.samples.len();
        if count >= n {
            if self.silent_samples < n {
                self.samples.fill((0., 0.));
                self.silent_samples = n;
            }
            self.cursor = self.cursor.wrapping_add(count) & (n - 1);
            return;
        }
        let first = count.min(n - self.cursor);
        self.samples[self.cursor..self.cursor + first].fill((0., 0.));
        self.samples[..(count - first).min(self.cursor)].fill((0., 0.));
        self.cursor = (self.cursor + count) & (n - 1);
        self.silent_samples = (self.silent_samples + count).min(n);
    }

    pub(super) fn power(&mut self) -> Bands {
        let n = self.samples.len();
        if self.silent_samples >= n {
            return [0.0; BANDS];
        }
        let shift = usize::BITS - n.trailing_zeros();
        for (i, w) in self.window.iter().enumerate() {
            let (l, r) = self.samples[(self.cursor + i) & (n - 1)];
            self.fft[i.reverse_bits() >> shift] = (l * w, r * w);
        }
        let mut width = 2;
        while width <= n {
            for block in self.fft.chunks_exact_mut(width) {
                let (left, right) = block.split_at_mut(width / 2);
                for (i, (a, b)) in left.iter_mut().zip(right).enumerate() {
                    let (s, c) = self.roots[i * (n / width)];
                    let t = (c * b.0 - s * b.1, s * b.0 + c * b.1);
                    *b = (a.0 - t.0, a.1 - t.1);
                    *a = (a.0 + t.0, a.1 + t.1);
                }
            }
            width *= 2;
        }
        let mut energy = [0.0; BANDS];
        let power = |(x, y): Pair| x * x + y * y;
        for (i, &(band, frac, weight)) in self.bins.iter().enumerate() {
            let p = weight * (power(self.fft[i + 1]) + power(self.fft[n - i - 1]));
            energy[band] += p * (1.0 - frac);
            if band + 1 < BANDS {
                energy[band + 1] += p * frac;
            }
        }
        energy.map(|p| p.sqrt() * 2.0 / n as f32)
    }
}

#[derive(Default)]
pub(super) struct Envelope {
    reference: f32,
    quiet_time: f32,
    local: Bands,
    smooth: Bands,
    history: Bands,
}

impl Envelope {
    /// Shared headroom plus a slower per-band reference. A shared floor keeps
    /// leakage and the noise between notes from growing into full-height peaks.
    pub(super) fn update(&mut self, levels: Bands, dt: f32) -> [u8; BANDS] {
        let loudest = levels.into_iter().fold(0.0, f32::max);
        // A sustained volume cut should not leave the next track flat for seconds.
        self.quiet_time = if loudest < 0.03 * self.reference {
            self.quiet_time + dt
        } else {
            0.0
        };
        if self.quiet_time >= 0.25 {
            self.local.fill(0.0);
            self.reference = 0.0;
            self.quiet_time = 0.0;
        }
        self.reference = loudest.max(self.reference * (-dt / 0.65).exp()).max(0.0001);
        let attack = 1.0 - (-dt / 0.013).exp();
        let release = 1.0 - (-dt / 0.105).exp();
        let decay = (-dt / 1.1).exp();
        std::array::from_fn(|i| {
            let level = levels[i];
            self.local[i] = level.max(self.local[i] * decay);
            let reference = 0.76 * self.local[i] + 0.24 * self.reference;
            let x = (level - 0.018 * self.reference).max(0.0) / reference;
            let target = 1.32 * x / (0.46 + x);
            let v = &mut self.smooth[i];
            *v += (target - *v) * if target > *v { attack } else { release };
            (*v * 255.0).round() as u8
        })
    }

    /// Meter fallback only. Stagger recent peaks and transients across the dock.
    pub(super) fn fallback(&mut self, peak: f32, dt: f32) -> [u8; BANDS] {
        self.history.rotate_right(1);
        self.history[0] = peak.clamp(0.0, 1.0);
        let levels = std::array::from_fn(|i| {
            let j = (i * 3) % 14;
            let transient = (self.history[j] - self.history[j + 3]).max(0.0);
            self.history[j] * [0.9, 0.14, 0.48, 0.03, 0.25][i % 5] + transient * 0.6
        });
        self.update(levels, dt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(rate: u32, hz: f32, gain: f32) -> Bands {
        let mut fft = Analyzer::new(rate);
        for i in 0..rate / 16 {
            let v = gain * (TAU * hz * i as f32 / rate as f32).sin();
            fft.push((v, -v));
        }
        fft.power()
    }

    #[test]
    fn silent_packets_wrap_like_samples() {
        let mut a = Analyzer::new(48000);
        let mut b = Analyzer::new(48000);
        for count in [1800, 512, 4800] {
            a.push((1., 1.));
            b.push((1., 1.));
            a.silence(count);
            for _ in 0..count { b.push((0., 0.)); }
            assert_eq!(a.samples, b.samples);
            assert_eq!(a.cursor, b.cursor);
        }
    }

    #[test]
    fn log_bands_resolve_stereo_tones() {
        for rate in [44100, 48000, 96000] {
            for (hz, expected) in [(40., 0), (100., 3), (850., 10), (6500., 17), (13000., 19)] {
                let levels = tone(rate, hz, 0.5);
                let peak = levels.into_iter().fold(0., f32::max);
                assert!(
                    peak > 0.1 && levels[expected] > peak * 0.65,
                    "{hz} Hz at {rate}: {levels:?}"
                );
                assert!(levels[(expected + 10) % BANDS] < peak * 0.005);
            }
        }
    }

    #[test]
    fn gain_tracks_volume_and_releases_to_silence() {
        let mut env = Envelope::default();
        for gain in [0.001, 0.99, 0.0005] {
            let levels = tone(48000, 100., gain);
            for _ in 0..16 {
                env.update(levels, 0.025);
            }
            let bands = env.update(levels, 0.025);
            assert!((200..245).contains(&bands[3]));
            assert_eq!(bands[15], 0);
            assert!((1..bands[3]).contains(&env.update([0.; BANDS], 0.025)[3]));
        }
        for _ in 0..30 {
            env.update([0.; BANDS], 0.025);
        }
        assert_eq!(env.update([0.; BANDS], 0.025), [0; BANDS]);
    }

    #[test]
    fn fallback_follows_meter_then_settles() {
        let mut env = Envelope::default();
        assert_eq!(env.fallback(0., 0.025), [0; BANDS]);
        let beat = env.fallback(0.003, 0.025);
        assert!(beat[0] > 160 && beat[1] == 0);
        assert!(env.fallback(0., 0.025)[5] > 0);
        for _ in 0..60 {
            env.fallback(0., 0.025);
        }
        assert_eq!(env.fallback(0., 0.025), [0; BANDS]);
    }
}
