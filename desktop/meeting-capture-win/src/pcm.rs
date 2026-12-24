//! From the format of the sound device to mono 16-bit PCM at 16 kHz. No Windows calls here.

use std::f64::consts::PI;
use std::time::Duration;

pub const RATE: u32 = 16_000;

/// Zero crossings of the filter on each side: enough to keep sound above 8 kHz from folding
/// into speech.
const FILTER_WIDTH: f64 = 16.0;
/// Middle of the filter's slope, a little below the highest frequency that fits.
const CUTOFF: f64 = 0.92;

/// A device that delivers nothing for this long counts as silent. Shorter gaps are only packets
/// that are still on their way.
const SILENT_AFTER: Duration = Duration::from_millis(200);

/// Mixes interleaved samples to one channel. A surround device plays an ordinary call on its two
/// front channels only, so `System` adds up all channels but divides by two at most; otherwise
/// the call would be four times quieter on eight channels.
pub fn mix_to_mono(samples: &[f32], channels: usize, source: super::Source) -> Vec<f32> {
    let divisor = match source {
        super::Source::Microphone => channels,
        super::Source::System => channels.min(2),
    } as f32;
    samples
        .chunks_exact(channels)
        .map(|frame| frame.iter().sum::<f32>() / divisor)
        .collect()
}

pub fn to_pcm(samples: &[f32]) -> Vec<u8> {
    samples
        .iter()
        .flat_map(|s| ((s.clamp(-1.0, 1.0) * 32767.0).round() as i16).to_le_bytes())
        .collect()
}

/// Windowed sinc resampler for any whole input rate. It counts in fractions, so it does not
/// drift in a long meeting, and the size of the packets does not change the result.
pub struct Resampler {
    /// One set of filter weights for each position an output sample can have between two inputs.
    phases: Vec<Vec<f32>>,
    /// Input samples from one output sample to the next: `whole + part / phases.len()`.
    whole: usize,
    part: usize,
    phase: usize,
    pending: Vec<f32>,
    /// First pending sample that the next output needs.
    next: usize,
}

impl Resampler {
    pub fn new(input_rate: u32) -> Self {
        let divisor = gcd(input_rate, RATE);
        let (step, count) = (input_rate / divisor, RATE / divisor);
        let ratio = f64::from(input_rate) / f64::from(RATE);
        let half = (FILTER_WIDTH * ratio.max(1.0)).ceil();
        let cutoff = CUTOFF / ratio.max(1.0);
        let taps = 2 * half as usize;
        let phases = (0..count)
            .map(|phase| {
                let centre = half - 1.0 + f64::from(phase) / f64::from(count);
                let weights: Vec<f64> = (0..taps)
                    .map(|i| weight(i as f64 - centre, cutoff, half))
                    .collect();
                // Without this the volume would depend on the position.
                let sum: f64 = weights.iter().sum();
                weights.iter().map(|w| (w / sum) as f32).collect()
            })
            .collect();
        Self {
            phases,
            whole: (step / count) as usize,
            part: (step % count) as usize,
            phase: 0,
            // The first output sample is centred on the first input sample.
            pending: vec![0.0; half as usize - 1],
            next: 0,
        }
    }

    pub fn push(&mut self, input: &[f32]) -> Vec<f32> {
        self.pending.extend_from_slice(input);
        let mut output = Vec::new();
        loop {
            let weights = &self.phases[self.phase];
            let Some(window) = self.pending.get(self.next..self.next + weights.len()) else {
                break;
            };
            output.push(window.iter().zip(weights).map(|(s, w)| s * w).sum());
            self.phase += self.part;
            self.next += self.whole + self.phase / self.phases.len();
            self.phase %= self.phases.len();
        }
        let used = self.next.min(self.pending.len());
        self.pending.drain(..used);
        self.next -= used;
        output
    }
}

fn weight(distance: f64, cutoff: f64, half: f64) -> f64 {
    if distance.abs() >= half {
        return 0.0;
    }
    let x = PI * distance * cutoff;
    let sinc = if x == 0.0 { 1.0 } else { x.sin() / x };
    sinc * (0.5 + 0.5 * (PI * distance / half).cos())
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

/// Keeps the recording as long as the meeting. Windows delivers no computer sound at all while
/// nothing plays, and neither device delivers any while the user changes to another one. The
/// transcript takes its times from the number of samples, so the gaps have to be written.
#[derive(Default)]
pub struct Timeline {
    written: u64,
    last_sound: Duration,
}

impl Timeline {
    /// `now` is the time since the recording started.
    pub fn sound(&mut self, now: Duration, samples: &[f32]) -> Vec<u8> {
        self.last_sound = now;
        self.written += samples.len() as u64;
        to_pcm(samples)
    }

    /// The silence that is due at `now`, for when the device delivered nothing.
    pub fn silence(&mut self, now: Duration) -> Vec<u8> {
        if now.saturating_sub(self.last_sound) < SILENT_AFTER {
            return Vec::new();
        }
        let expected = now.as_micros() as u64 * u64::from(RATE) / 1_000_000;
        let missing = expected.saturating_sub(self.written);
        self.written += missing;
        vec![0; missing as usize * 2]
    }
}

#[cfg(test)]
mod tests {
    use super::super::Source;
    use super::*;

    fn tone(frequency: f64, rate: u32, seconds: f64) -> Vec<f32> {
        (0..(f64::from(rate) * seconds) as usize)
            .map(|i| (2.0 * PI * frequency * i as f64 / f64::from(rate)).sin() as f32)
            .collect()
    }

    /// Loudness without the first and last samples, where the filter sees the edges.
    fn loudness(samples: &[f32]) -> f32 {
        let middle = &samples[200..samples.len() - 200];
        (middle.iter().map(|s| s * s).sum::<f32>() / middle.len() as f32).sqrt()
    }

    #[test]
    fn mixes_channels_without_losing_a_call_on_surround_devices() {
        let stereo = [0.5, 0.1, -0.5, -0.1];
        for source in [Source::Microphone, Source::System] {
            let mono = mix_to_mono(&stereo, 2, source);
            assert!((mono[0] - 0.3).abs() < 1e-6 && (mono[1] + 0.3).abs() < 1e-6);
            assert_eq!(mix_to_mono(&[0.25, 0.5], 1, source), [0.25, 0.5]);
        }
        let surround = [0.4, 0.4, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        assert!((mix_to_mono(&surround, 8, Source::System)[0] - 0.4).abs() < 1e-6);
        // Every microphone of an array hears the same voice.
        assert!((mix_to_mono(&[0.4; 4], 4, Source::Microphone)[0] - 0.4).abs() < 1e-6);
    }

    #[test]
    fn writes_little_endian_and_clips_instead_of_wrapping() {
        assert_eq!(
            to_pcm(&[0.0, 1.0, -1.0, 2.0, -2.0]),
            [0, 0, 0xff, 0x7f, 0x01, 0x80, 0xff, 0x7f, 0x01, 0x80]
        );
    }

    #[test]
    fn every_device_rate_keeps_length_pitch_and_volume() {
        for rate in [
            8_000, 11_025, 16_000, 22_050, 32_000, 44_100, 48_000, 96_000, 192_000,
        ] {
            let out = Resampler::new(rate).push(&tone(1_000.0, rate, 1.0));
            assert!(
                (15_950..=16_000).contains(&out.len()),
                "{rate}: {}",
                out.len()
            );
            let wanted = tone(1_000.0, RATE, 1.0);
            let off = out[200..15_700]
                .iter()
                .zip(&wanted[200..])
                .map(|(a, b)| (a - b).abs())
                .fold(0.0, f32::max);
            assert!(off < 0.01, "{rate}: off by {off}");
        }
    }

    #[test]
    fn sound_that_does_not_fit_is_removed_and_not_folded_into_speech() {
        for (rate, frequency) in [(48_000, 9_000.0), (48_000, 15_000.0), (44_100, 12_000.0)] {
            let out = Resampler::new(rate).push(&tone(frequency, rate, 1.0));
            assert!(
                loudness(&out) < 0.005,
                "{rate} {frequency}: {}",
                loudness(&out)
            );
        }
    }

    #[test]
    fn packet_size_does_not_change_the_result() {
        let input = tone(440.0, 44_100, 0.5);
        let whole = Resampler::new(44_100).push(&input);
        for size in [1, 7, 441, 480] {
            let mut resampler = Resampler::new(44_100);
            let parts: Vec<f32> = input.chunks(size).flat_map(|c| resampler.push(c)).collect();
            assert_eq!(parts, whole, "packets of {size}");
        }
    }

    #[test]
    fn a_minute_of_packets_does_not_drift() {
        let mut resampler = Resampler::new(44_100);
        let packet = vec![0.0; 441];
        let written: usize = (0..6_000).map(|_| resampler.push(&packet).len()).sum();
        assert!((959_950..=960_000).contains(&written), "{written}");
    }

    #[test]
    fn silence_fills_exactly_the_time_without_sound() {
        let ms = Duration::from_millis;
        let mut timeline = Timeline::default();
        // The device needed half a second to open.
        assert_eq!(timeline.silence(ms(500)).len(), 8_000 * 2);
        assert_eq!(timeline.sound(ms(600), &[0.5; 1_600]).len(), 1_600 * 2);
        // A late packet is not silence.
        assert!(timeline.silence(ms(700)).is_empty());
        // Nothing plays for the rest of the minute.
        let mut written = 9_600;
        for now in (800..=60_000).step_by(20) {
            written += timeline.silence(ms(now)).len() / 2;
        }
        assert_eq!(written, 60 * 16_000);
        // Sound that follows is at most one packet early, and the next silence makes up for it.
        timeline.sound(ms(60_005), &[0.5; 160]);
        assert_eq!(timeline.silence(ms(61_005)).len() / 2, 16_080 - 160);
    }
}
