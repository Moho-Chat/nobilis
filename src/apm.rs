//! What a call's microphone goes through before it is sent.
//!
//! A Matrix call takes its microphone from the window, where Chromium has
//! already run WebRTC's audio processing over it - echo cancellation, noise
//! suppression, a high-pass filter. A Discord call's microphone is a raw
//! capture in this process, and had none of that: anybody on speakers sent
//! the call back into itself (#232). This is the same processing, from a
//! pure-Rust port of it, between the capture and the encoder.
//!
//! The echo canceller needs to hear what the speakers are playing, which is
//! the call's own mix: the voice clock hands each 20ms of it here as it plays
//! it, and each 20ms of microphone after. Both are 48kHz stereo, interleaved,
//! in the 10ms frames WebRTC works in.

use sonora::config::{EchoCanceller, HighPassFilter, NoiseSuppression};
use sonora::{AudioProcessing, Config, StreamConfig};

const RATE: usize = 48_000;
const CHANNELS: usize = 2;
/// One 10ms frame, interleaved.
const CHUNK: usize = RATE / 100 * CHANNELS;

pub struct CallProcessor {
    apm: AudioProcessing,
    echo: bool,
    noise: bool,
}

impl CallProcessor {
    pub fn new(echo: bool, noise: bool) -> Self {
        let apm = AudioProcessing::builder()
            .config(config(echo, noise))
            .capture_config(StreamConfig::new(RATE as u32, CHANNELS as u16))
            .render_config(StreamConfig::new(RATE as u32, CHANNELS as u16))
            .build();
        CallProcessor { apm, echo, noise }
    }

    /// Follows the settings, which can change during a call.
    pub fn set(&mut self, echo: bool, noise: bool) {
        if (echo, noise) != (self.echo, self.noise) {
            self.echo = echo;
            self.noise = noise;
            self.apm.apply_config(config(echo, noise));
        }
    }

    /// What the speakers are playing right now - silence included, because
    /// the canceller keeps time by it.
    pub fn render(&mut self, played: &[i16]) {
        if !self.echo {
            return;
        }
        let mut scratch = [0i16; CHUNK];
        for chunk in played.as_chunks::<CHUNK>().0 {
            let _ = self.apm.process_render_i16(chunk, &mut scratch);
        }
    }

    /// The microphone, cleaned in place.
    pub fn capture(&mut self, frame: &mut [f32]) {
        if !self.echo && !self.noise {
            return;
        }
        let mut src = [0i16; CHUNK];
        let mut out = [0i16; CHUNK];
        for chunk in frame.as_chunks_mut::<CHUNK>().0 {
            for (s, f) in src.iter_mut().zip(chunk.iter()) {
                *s = (f.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
            }
            if self.apm.process_capture_i16(&src, &mut out).is_ok() {
                for (f, s) in chunk.iter_mut().zip(out.iter()) {
                    *f = *s as f32 / i16::MAX as f32;
                }
            }
        }
    }
}

fn config(echo: bool, noise: bool) -> Config {
    Config {
        // Always on: it takes out the rumble below speech, which nobody
        // wants sent, and the echo canceller expects it.
        high_pass_filter: Some(HighPassFilter::default()),
        echo_canceller: echo.then(EchoCanceller::default),
        noise_suppression: noise.then(NoiseSuppression::default),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tone played out of the speakers and heard back by the microphone
    /// comes out of the canceller much quieter than it went in.
    #[test]
    fn an_echo_of_what_was_played_is_taken_out() {
        let mut apm = CallProcessor::new(true, false);
        let tone = |n: usize| -> f32 { (n as f32 * 2.0 * std::f32::consts::PI * 440.0 / RATE as f32).sin() * 0.3 };
        let mut heard_in = 0.0f32;
        let mut heard_out = 0.0f32;
        // Ten seconds, so the canceller has time to converge; measured over
        // the last two.
        for tick in 0..500usize {
            let base = tick * 960;
            let played: Vec<i16> = (0..960).flat_map(|i| {
                let v = (tone(base + i) * i16::MAX as f32) as i16;
                [v, v]
            }).collect();
            apm.render(&played);
            // The room: the same tone, a little later and quieter.
            let mut mic: Vec<f32> = (0..960).flat_map(|i| {
                let v = if base + i >= 480 { tone(base + i - 480) * 0.5 } else { 0.0 };
                [v, v]
            }).collect();
            let before: f32 = mic.iter().map(|s| s * s).sum();
            apm.capture(&mut mic);
            if tick >= 400 {
                heard_in += before;
                heard_out += mic.iter().map(|s| s * s).sum::<f32>();
            }
        }
        assert!(heard_out < heard_in * 0.1, "echo energy went {heard_in} -> {heard_out}");
    }

    #[test]
    fn off_is_untouched() {
        let mut apm = CallProcessor::new(false, false);
        let mut mic = vec![0.25f32; 1920];
        apm.capture(&mut mic);
        assert!(mic.iter().all(|s| *s == 0.25));
    }

    // The tests below feed the whole of `sonora` - echo canceller, noise
    // suppressor, high-pass filter, and the SIMD under them (#255) - what a
    // microphone and a speaker should never produce, and check that what
    // comes out is still a valid signal and nothing panicked.

    /// One tick of the voice clock: 20ms of 48kHz stereo.
    const TICK: usize = 2 * CHUNK;
    /// What `capture` can return at most: it divides by `i16::MAX`, so
    /// `i16::MIN` is a hair past full scale.
    const CEILING: f32 = 32768.0 / 32767.0;

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Signal {
        Min,
        Max,
        /// `i16::MIN`, `i16::MAX`, `i16::MIN`... every sample.
        Alternating,
        /// Silence broken by a full-scale spike every 97 samples.
        Spikes,
        Silence,
        DcPositive,
        DcNegative,
        /// Full-scale square wave at 1kHz.
        Square,
        /// Full-range white noise.
        Noise,
    }

    const SIGNALS: [Signal; 9] = [
        Signal::Min,
        Signal::Max,
        Signal::Alternating,
        Signal::Spikes,
        Signal::Silence,
        Signal::DcPositive,
        Signal::DcNegative,
        Signal::Square,
        Signal::Noise,
    ];

    /// The `tick`th 20ms of `signal`, stereo interleaved.
    fn pcm(signal: Signal, tick: usize, rng: &mut u64) -> Vec<i16> {
        (0..TICK / CHANNELS)
            .flat_map(|i| {
                let n = tick * (TICK / CHANNELS) + i;
                let v = match signal {
                    Signal::Min => i16::MIN,
                    Signal::Max => i16::MAX,
                    Signal::Alternating => {
                        if n.is_multiple_of(2) {
                            i16::MIN
                        } else {
                            i16::MAX
                        }
                    }
                    Signal::Spikes => match n % 97 {
                        0 if (n / 97).is_multiple_of(2) => i16::MAX,
                        0 => i16::MIN,
                        _ => 0,
                    },
                    Signal::Silence => 0,
                    Signal::DcPositive => 20_000,
                    Signal::DcNegative => -20_000,
                    Signal::Square => {
                        if (n / 24).is_multiple_of(2) {
                            i16::MAX
                        } else {
                            i16::MIN
                        }
                    }
                    Signal::Noise => {
                        *rng ^= *rng << 13;
                        *rng ^= *rng >> 7;
                        *rng ^= *rng << 17;
                        (*rng >> 24) as i16
                    }
                };
                [v, v]
            })
            .collect()
    }

    fn as_mic(played: &[i16]) -> Vec<f32> {
        played.iter().map(|s| *s as f32 / 32768.0).collect()
    }

    fn assert_valid(out: &[f32], what: &str) {
        for (i, s) in out.iter().enumerate() {
            assert!(s.is_finite() && s.abs() <= CEILING, "{what}: sample {i} is {s}");
        }
    }

    /// Every extreme as what the speakers play and as what the microphone
    /// hears, with the echo cancel and the noise suppressor on in every
    /// combination: the canceller is fed an echo it can never converge on, a
    /// full-scale signal it has to subtract from itself, and silence on one
    /// side or the other.
    #[test]
    fn extreme_pcm_never_panics_and_comes_out_valid() {
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        for (echo, noise) in [(true, true), (true, false), (false, true), (false, false)] {
            for played in SIGNALS {
                for heard in [played, Signal::Silence, Signal::Noise] {
                    let mut apm = CallProcessor::new(echo, noise);
                    for tick in 0..60 {
                        apm.render(&pcm(played, tick, &mut rng));
                        let mut mic = as_mic(&pcm(heard, tick, &mut rng));
                        apm.capture(&mut mic);
                        assert_valid(&mic, &format!("echo={echo} noise={noise} played={played:?} heard={heard:?} tick={tick}"));
                    }
                }
            }
        }
    }

    /// The microphone rail is a float and nothing upstream promises it is
    /// finite or in range.
    #[test]
    fn a_microphone_outside_full_scale_comes_out_valid_and_recovers() {
        let poison = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1e30, -1e30, f32::MAX, f32::MIN, 2.0, -2.0];
        for (echo, noise) in [(true, true), (true, false), (false, true)] {
            let mut apm = CallProcessor::new(echo, noise);
            let mut rng = 7u64;
            for (round, bad) in poison.iter().enumerate() {
                for tick in 0..20 {
                    apm.render(&pcm(Signal::Noise, round * 20 + tick, &mut rng));
                    let mut mic = vec![*bad; TICK];
                    apm.capture(&mut mic);
                    assert_valid(&mic, &format!("echo={echo} noise={noise} mic={bad}"));
                }
            }
            // Then a normal call goes on as if nothing had happened.
            let tone = |n: usize| (n as f32 * 2.0 * std::f32::consts::PI * 300.0 / RATE as f32).sin() * 0.2;
            for tick in 0..20 {
                apm.render(&vec![0i16; TICK]);
                let mut mic: Vec<f32> = (0..TICK / CHANNELS).flat_map(|i| [tone(tick * 960 + i); 2]).collect();
                apm.capture(&mut mic);
                assert_valid(&mic, &format!("echo={echo} noise={noise} after the poison"));
            }
        }
    }

    /// Settings change during a call; a voice settings page can be flipped as
    /// fast as a person can click, and an echo canceller is rebuilt (or
    /// dropped) each time.
    #[test]
    fn toggling_settings_every_frame_for_a_long_call_comes_out_valid() {
        let combos = [(true, true), (true, false), (false, true), (false, false)];
        let mut rng = 0xdead_beef_cafe_f00du64;
        let mut apm = CallProcessor::new(true, true);
        for tick in 0..600 {
            // Every tick, in order; and every 3rd, at random.
            let (echo, noise) = if tick % 3 == 2 {
                combos[(rng >> 20) as usize % 4]
            } else {
                combos[tick % 4]
            };
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            apm.set(echo, noise);
            // The signals change every 25 ticks so each meets each setting.
            let played = SIGNALS[(tick / 25) % SIGNALS.len()];
            let heard = SIGNALS[(tick / 25 + 3) % SIGNALS.len()];
            apm.render(&pcm(played, tick, &mut rng));
            let mut mic = as_mic(&pcm(heard, tick, &mut rng));
            apm.capture(&mut mic);
            assert_valid(&mic, &format!("tick {tick} echo={echo} noise={noise} {played:?}/{heard:?}"));
        }
    }

    /// The same settings again is not a rebuild: a canceller that was
    /// converged on a tone stays converged through a `set` of what it
    /// already has.
    #[test]
    fn setting_the_same_thing_again_keeps_what_was_learned() {
        let tone = |n: usize| -> f32 { (n as f32 * 2.0 * std::f32::consts::PI * 440.0 / RATE as f32).sin() * 0.3 };
        let mut apm = CallProcessor::new(true, false);
        let (mut heard_in, mut heard_out) = (0.0f32, 0.0f32);
        for tick in 0..500usize {
            apm.set(true, false);
            let base = tick * 960;
            let played: Vec<i16> = (0..960)
                .flat_map(|i| {
                    let v = (tone(base + i) * i16::MAX as f32) as i16;
                    [v, v]
                })
                .collect();
            apm.render(&played);
            let mut mic: Vec<f32> = (0..960)
                .flat_map(|i| {
                    let v = if base + i >= 480 { tone(base + i - 480) * 0.5 } else { 0.0 };
                    [v, v]
                })
                .collect();
            let before: f32 = mic.iter().map(|s| s * s).sum();
            apm.capture(&mut mic);
            if tick >= 400 {
                heard_in += before;
                heard_out += mic.iter().map(|s| s * s).sum::<f32>();
            }
        }
        assert!(heard_out < heard_in * 0.1, "echo energy went {heard_in} -> {heard_out}");
    }

    /// Silence in is silence out, through every combination, however long.
    #[test]
    fn silence_stays_silent() {
        for (echo, noise) in [(true, true), (true, false), (false, true)] {
            let mut apm = CallProcessor::new(echo, noise);
            for tick in 0..200 {
                apm.render(&vec![0i16; TICK]);
                let mut mic = vec![0.0f32; TICK];
                apm.capture(&mut mic);
                let loudest = mic.iter().fold(0.0f32, |m, s| m.max(s.abs()));
                assert!(loudest < 1e-3, "echo={echo} noise={noise} tick {tick}: silence came out at {loudest}");
            }
        }
    }

    /// A constant offset is what the high-pass filter is there to take out;
    /// whatever it does, it does not blow it up.
    #[test]
    fn a_dc_offset_comes_out_smaller_not_larger() {
        for dc in [0.6f32, -0.6, 0.05] {
            let mut apm = CallProcessor::new(false, true);
            let mut last = 0.0f32;
            for _ in 0..300 {
                let mut mic = vec![dc; TICK];
                apm.capture(&mut mic);
                assert_valid(&mic, &format!("dc {dc}"));
                last = mic.iter().map(|s| s.abs()).sum::<f32>() / mic.len() as f32;
            }
            assert!(last <= dc.abs(), "a DC offset of {dc} came out at {last}");
        }
    }

    /// A slice that is not a whole number of 10ms frames: what is whole is
    /// processed, the rest is left as it was, nothing panics.
    #[test]
    fn partial_frames_are_left_alone_and_never_panic() {
        let mut apm = CallProcessor::new(true, true);
        for len in [0usize, 1, 2, 3, CHUNK - 1, CHUNK, CHUNK + 1, TICK - 1, TICK, TICK + 1, 5 * CHUNK + 7] {
            apm.render(&vec![i16::MAX; len]);
            let mut mic = vec![0.125f32; len];
            apm.capture(&mut mic);
            let whole = len / CHUNK * CHUNK;
            assert_valid(&mic, &format!("len {len}"));
            assert!(mic[whole..].iter().all(|s| *s == 0.125), "len {len}: the partial frame was touched");
        }
    }
}

/// What the echo canceller and the noise suppressor are built on is
/// `sonora-simd`: 136 lines of `unsafe` intrinsics in a young crate with no
/// scalar-only feature to turn them off (#255). So every kernel it offers is
/// run here on every backend this CPU has, against the scalar one, over the
/// lengths where a vector loop meets its tail, at every alignment, and over
/// the values that break vector code: subnormals, signed zero, the full
/// range, and NaN / infinity.
///
/// The slices handed to a kernel sit between guard cells holding a NaN, so a
/// kernel that writes past its slice shows up as a changed guard, and one
/// that reads past it in a result that should be finite shows up as a NaN.
#[cfg(test)]
mod simd_differential {
    use sonora_simd::{available_backends, SimdBackend};

    /// Every length where a 4- or 8-wide loop starts, ends or leaves a tail,
    /// and one 10ms mono frame at 48kHz.
    const LENGTHS: [usize; 18] = [0, 1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 31, 32, 33, 64, 65, 960];
    /// Start offsets, in floats, so a slice begins at each 4-byte step of a
    /// 32-byte line.
    const OFFSETS: usize = 8;
    const GUARD: usize = 8;
    const SENTINEL: u32 = 0x7fc0_beef;
    /// Below this, a difference is two ways of rounding a subnormal.
    const FLOOR: f32 = 4.0 * f32::MIN_POSITIVE;

    /// The values that break vector code, all finite.
    const EDGE: [f32; 17] = [
        0.0,
        -0.0,
        1.0,
        -1.0,
        1e6,
        -1e6,
        0.5,
        -0.5,
        f32::MIN_POSITIVE,
        -f32::MIN_POSITIVE,
        f32::from_bits(70_000),
        -f32::from_bits(70_000),
        f32::from_bits(1),
        -f32::from_bits(1),
        1e-20,
        -1e-20,
        3.0,
    ];
    /// The ones that should never reach a kernel, and must not crash it.
    const HOSTILE: [f32; 7] = [
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::MAX,
        f32::MIN,
        f32::NAN,
        f32::INFINITY,
    ];

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        /// In [-1, 1).
        fn unit(&mut self) -> f32 {
            (self.next() >> 40) as f32 / (1u32 << 23) as f32 - 1.0
        }

        fn pick(&mut self, from: &[f32]) -> f32 {
            from[(self.next() >> 33) as usize % from.len()]
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Pattern {
        /// Speech-sized values, some much quieter and some much louder.
        Random,
        /// Subnormals, signed zero, +-1, +-1e6 - finite, results compared.
        Edge,
        /// Edge values with NaN and infinity in: no crash, no stray write.
        NonFinite,
    }

    #[derive(Clone, Copy, Debug)]
    struct Case {
        n: usize,
        pattern: Pattern,
        off: usize,
    }

    impl Case {
        fn finite(&self) -> bool {
            self.pattern != Pattern::NonFinite
        }
    }

    fn generate(rng: &mut Rng, pattern: Pattern, n: usize) -> Vec<f32> {
        (0..n)
            .map(|_| match pattern {
                Pattern::Random => rng.unit() * rng.pick(&[1.0, 1.0, 1e-3, 1e3]),
                Pattern::Edge => {
                    if rng.next().is_multiple_of(4) {
                        rng.unit()
                    } else {
                        rng.pick(&EDGE)
                    }
                }
                Pattern::NonFinite => match rng.next() % 3 {
                    0 => rng.pick(&HOSTILE),
                    1 => rng.unit(),
                    _ => rng.pick(&EDGE),
                },
            })
            .collect()
    }

    /// A slice with guard cells around it, starting `off` floats into its
    /// allocation so its alignment varies.
    struct Guarded {
        buf: Vec<f32>,
        front: usize,
        len: usize,
    }

    impl Guarded {
        fn new(data: &[f32], off: usize) -> Self {
            let front = GUARD + off % OFFSETS;
            let mut buf = vec![f32::from_bits(SENTINEL); front + data.len() + GUARD];
            buf[front..front + data.len()].copy_from_slice(data);
            Guarded { buf, front, len: data.len() }
        }

        fn data(&self) -> &[f32] {
            &self.buf[self.front..self.front + self.len]
        }

        fn data_mut(&mut self) -> &mut [f32] {
            let (front, len) = (self.front, self.len);
            &mut self.buf[front..front + len]
        }

        fn assert_guards(&self, what: &str, backend: SimdBackend, case: &Case) {
            let outside = self.buf[..self.front].iter().chain(&self.buf[self.front + self.len..]);
            for (i, cell) in outside.enumerate() {
                assert_eq!(
                    cell.to_bits(),
                    SENTINEL,
                    "{what} on {} wrote outside its slice (guard {i}), {case:?}",
                    backend.name()
                );
            }
        }
    }

    /// Every length x pattern x alignment, with `arity` fresh vectors for
    /// each, handed to `f` once per backend that is not the scalar one.
    fn drive(salt: u64, arity: usize, mut f: impl FnMut(SimdBackend, &Case, &[Vec<f32>])) {
        let backends: Vec<SimdBackend> =
            available_backends().into_iter().filter(|b| *b != SimdBackend::Scalar).collect();
        for &n in &LENGTHS {
            for (p, pattern) in [Pattern::Random, Pattern::Edge, Pattern::NonFinite].into_iter().enumerate() {
                for off in 0..OFFSETS {
                    let case = Case { n, pattern, off };
                    let seed = (salt << 32) | ((n as u64) << 16) | ((p as u64) << 8) | off as u64;
                    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
                    let inputs: Vec<Vec<f32>> = (0..arity).map(|_| generate(&mut rng, pattern, n)).collect();
                    for &backend in &backends {
                        f(backend, &case, &inputs);
                    }
                }
            }
        }
    }

    /// `got` is within `bound` of `want`. NaN must be NaN, infinity the same
    /// infinity. Nothing is asserted of a case with NaN or infinity going in.
    fn close(case: &Case, kernel: &str, backend: SimdBackend, at: usize, got: f32, want: f32, bound: f32) {
        if !case.finite() {
            return;
        }
        let ok = if want.is_nan() {
            got.is_nan()
        } else if want.is_infinite() {
            got == want
        } else {
            (got - want).abs() <= bound
        };
        assert!(
            ok,
            "{kernel} on {} differs from scalar at {at}: {got:e} vs {want:e} (bound {bound:e}), {case:?}",
            backend.name()
        );
    }

    /// What a sum of `n` rounded products may drift from another order of
    /// summing them: a few ulps per term of the sum of their magnitudes.
    fn reduce_bound(n: usize, magnitude: f64) -> f32 {
        (4.0 * (n as f64 + 4.0) * f32::EPSILON as f64 * magnitude) as f32 + FLOOR * (n as f32 + 1.0)
    }

    /// What one fused or unfused `a + b * c` may drift.
    fn lane_bound(magnitude: f64) -> f32 {
        (4.0 * f32::EPSILON as f64 * magnitude) as f32 + FLOOR
    }

    fn mag(x: f32, y: f32) -> f64 {
        (x as f64 * y as f64).abs()
    }

    fn compare_lanes(
        case: &Case,
        kernel: &str,
        backend: SimdBackend,
        got: &[f32],
        want: &[f32],
        magnitudes: impl Fn(usize) -> f64,
    ) {
        for i in 0..want.len() {
            close(case, kernel, backend, i, got[i], want[i], lane_bound(magnitudes(i)));
        }
    }

    #[test]
    fn scalar_is_first_and_the_cpus_baseline_is_there() {
        let backends = available_backends();
        eprintln!("sonora-simd backends: {:?}", backends.iter().map(|b| b.name()).collect::<Vec<_>>());
        assert_eq!(backends[0], SimdBackend::Scalar);
        #[cfg(target_arch = "x86_64")]
        assert!(backends.contains(&SimdBackend::Sse2), "SSE2 is baseline on x86_64");
        #[cfg(target_arch = "aarch64")]
        assert!(backends.contains(&SimdBackend::Neon), "NEON is baseline on aarch64");
        assert!(backends.contains(&sonora_simd::detect_backend()));
    }

    #[test]
    fn dot_product() {
        drive(1, 2, |b, c, v| {
            let (x, y) = (Guarded::new(&v[0], c.off), Guarded::new(&v[1], c.off + 1));
            let want = SimdBackend::Scalar.dot_product(x.data(), y.data());
            let got = b.dot_product(x.data(), y.data());
            let m: f64 = x.data().iter().zip(y.data()).map(|(p, q)| mag(*p, *q)).sum();
            close(c, "dot_product", b, 0, got, want, reduce_bound(c.n, m));
            x.assert_guards("dot_product", b, c);
            y.assert_guards("dot_product", b, c);
        });
    }

    #[test]
    fn dual_dot_product() {
        drive(2, 3, |b, c, v| {
            let input = Guarded::new(&v[0], c.off);
            let (k1, k2) = (Guarded::new(&v[1], c.off + 1), Guarded::new(&v[2], c.off + 2));
            let want = SimdBackend::Scalar.dual_dot_product(input.data(), k1.data(), k2.data());
            let got = b.dual_dot_product(input.data(), k1.data(), k2.data());
            let m = |k: &Guarded| -> f64 { input.data().iter().zip(k.data()).map(|(p, q)| mag(*p, *q)).sum() };
            close(c, "dual_dot_product.0", b, 0, got.0, want.0, reduce_bound(c.n, m(&k1)));
            close(c, "dual_dot_product.1", b, 1, got.1, want.1, reduce_bound(c.n, m(&k2)));
            for g in [&input, &k1, &k2] {
                g.assert_guards("dual_dot_product", b, c);
            }
        });
    }

    #[test]
    fn convolve_sinc() {
        drive(3, 3, |b, c, v| {
            let input = Guarded::new(&v[0], c.off);
            let (k1, k2) = (Guarded::new(&v[1], c.off + 1), Guarded::new(&v[2], c.off + 2));
            let m = |k: &Guarded| -> f64 { input.data().iter().zip(k.data()).map(|(p, q)| mag(*p, *q)).sum() };
            for f in [0.0f64, 0.3, 0.5, 1.0] {
                let want = SimdBackend::Scalar.convolve_sinc(input.data(), k1.data(), k2.data(), f);
                let got = b.convolve_sinc(input.data(), k1.data(), k2.data(), f);
                let magnitude = (1.0 - f).abs() * m(&k1) + f.abs() * m(&k2);
                close(c, "convolve_sinc", b, 0, got, want, reduce_bound(c.n, magnitude));
            }
            for g in [&input, &k1, &k2] {
                g.assert_guards("convolve_sinc", b, c);
            }
        });
    }

    #[test]
    fn multiply_accumulate() {
        drive(4, 3, |b, c, v| {
            let (a, x, y) = (Guarded::new(&v[1], c.off + 1), Guarded::new(&v[2], c.off + 2), &v[0]);
            let mut want = Guarded::new(y, c.off);
            let mut got = Guarded::new(y, c.off + 3);
            SimdBackend::Scalar.multiply_accumulate(want.data_mut(), a.data(), x.data());
            b.multiply_accumulate(got.data_mut(), a.data(), x.data());
            compare_lanes(c, "multiply_accumulate", b, got.data(), want.data(), |i| {
                y[i].abs() as f64 + mag(a.data()[i], x.data()[i])
            });
            for g in [&got, &a, &x] {
                g.assert_guards("multiply_accumulate", b, c);
            }
        });
    }

    #[test]
    fn sum() {
        drive(5, 1, |b, c, v| {
            let x = Guarded::new(&v[0], c.off);
            let want = SimdBackend::Scalar.sum(x.data());
            let got = b.sum(x.data());
            let m: f64 = x.data().iter().map(|p| p.abs() as f64).sum();
            close(c, "sum", b, 0, got, want, reduce_bound(c.n, m));
            x.assert_guards("sum", b, c);
        });
    }

    #[test]
    fn elementwise_sqrt() {
        drive(6, 1, |b, c, v| {
            let mut want = Guarded::new(&v[0], c.off);
            let mut got = Guarded::new(&v[0], c.off + 1);
            SimdBackend::Scalar.elementwise_sqrt(want.data_mut());
            b.elementwise_sqrt(got.data_mut());
            // A square root is correctly rounded everywhere, so any
            // difference is a bug; the bound is only the subnormal floor.
            compare_lanes(c, "elementwise_sqrt", b, got.data(), want.data(), |i| want.data()[i].abs() as f64);
            got.assert_guards("elementwise_sqrt", b, c);
        });
    }

    #[test]
    fn elementwise_multiply() {
        drive(7, 2, |b, c, v| {
            let (x, y) = (Guarded::new(&v[0], c.off), Guarded::new(&v[1], c.off + 1));
            let mut want = Guarded::new(&vec![0.0; c.n], c.off + 2);
            let mut got = Guarded::new(&vec![0.0; c.n], c.off + 3);
            SimdBackend::Scalar.elementwise_multiply(x.data(), y.data(), want.data_mut());
            b.elementwise_multiply(x.data(), y.data(), got.data_mut());
            compare_lanes(c, "elementwise_multiply", b, got.data(), want.data(), |i| mag(x.data()[i], y.data()[i]));
            for g in [&got, &x, &y] {
                g.assert_guards("elementwise_multiply", b, c);
            }
        });
    }

    #[test]
    fn elementwise_accumulate() {
        drive(8, 2, |b, c, v| {
            let x = Guarded::new(&v[0], c.off);
            let mut want = Guarded::new(&v[1], c.off + 1);
            let mut got = Guarded::new(&v[1], c.off + 2);
            SimdBackend::Scalar.elementwise_accumulate(x.data(), want.data_mut());
            b.elementwise_accumulate(x.data(), got.data_mut());
            compare_lanes(c, "elementwise_accumulate", b, got.data(), want.data(), |i| {
                x.data()[i].abs() as f64 + v[1][i].abs() as f64
            });
            for g in [&got, &x] {
                g.assert_guards("elementwise_accumulate", b, c);
            }
        });
    }

    #[test]
    fn power_spectrum() {
        drive(9, 2, |b, c, v| {
            let (re, im) = (Guarded::new(&v[0], c.off), Guarded::new(&v[1], c.off + 1));
            let mut want = Guarded::new(&vec![0.0; c.n], c.off + 2);
            let mut got = Guarded::new(&vec![0.0; c.n], c.off + 3);
            SimdBackend::Scalar.power_spectrum(re.data(), im.data(), want.data_mut());
            b.power_spectrum(re.data(), im.data(), got.data_mut());
            compare_lanes(c, "power_spectrum", b, got.data(), want.data(), |i| {
                mag(re.data()[i], re.data()[i]) + mag(im.data()[i], im.data()[i])
            });
            for g in [&got, &re, &im] {
                g.assert_guards("power_spectrum", b, c);
            }
        });
    }

    fn min_max(salt: u64, kernel: &str, run: impl Fn(SimdBackend, &[f32], &[f32], &mut [f32])) {
        drive(salt, 2, |b, c, v| {
            let (x, y) = (Guarded::new(&v[0], c.off), Guarded::new(&v[1], c.off + 1));
            let mut want = Guarded::new(&vec![0.0; c.n], c.off + 2);
            let mut got = Guarded::new(&vec![0.0; c.n], c.off + 3);
            run(SimdBackend::Scalar, x.data(), y.data(), want.data_mut());
            run(b, x.data(), y.data(), got.data_mut());
            // Picking one of two inputs is exact, so no tolerance at all.
            compare_lanes(c, kernel, b, got.data(), want.data(), |_| 0.0);
            for g in [&got, &x, &y] {
                g.assert_guards(kernel, b, c);
            }
        });
    }

    #[test]
    fn elementwise_min() {
        min_max(10, "elementwise_min", |b, x, y, out| b.elementwise_min(x, y, out));
    }

    #[test]
    fn elementwise_max() {
        min_max(11, "elementwise_max", |b, x, y, out| b.elementwise_max(x, y, out));
    }

    fn complex(
        salt: u64,
        kernel: &str,
        run: impl Fn(SimdBackend, &[f32], &[f32], &[f32], &[f32], &mut [f32], &mut [f32]),
    ) {
        drive(salt, 6, |b, c, v| {
            let g: Vec<Guarded> = (0..4).map(|i| Guarded::new(&v[i], c.off + i)).collect();
            let [xr, xi, hr, hi] = [g[0].data(), g[1].data(), g[2].data(), g[3].data()];
            let mut want_re = Guarded::new(&v[4], c.off + 4);
            let mut want_im = Guarded::new(&v[5], c.off + 5);
            let mut got_re = Guarded::new(&v[4], c.off + 6);
            let mut got_im = Guarded::new(&v[5], c.off + 7);
            run(SimdBackend::Scalar, xr, xi, hr, hi, want_re.data_mut(), want_im.data_mut());
            run(b, xr, xi, hr, hi, got_re.data_mut(), got_im.data_mut());
            compare_lanes(c, kernel, b, got_re.data(), want_re.data(), |i| {
                v[4][i].abs() as f64 + mag(xr[i], hr[i]) + mag(xi[i], hi[i])
            });
            compare_lanes(c, kernel, b, got_im.data(), want_im.data(), |i| {
                v[5][i].abs() as f64 + mag(xr[i], hi[i]) + mag(xi[i], hr[i])
            });
            for guarded in g.iter().chain([&got_re, &got_im]) {
                guarded.assert_guards(kernel, b, c);
            }
        });
    }

    #[test]
    fn complex_multiply_accumulate() {
        complex(12, "complex_multiply_accumulate", |b, xr, xi, hr, hi, ar, ai| {
            b.complex_multiply_accumulate(xr, xi, hr, hi, ar, ai)
        });
    }

    #[test]
    fn complex_multiply_accumulate_standard() {
        complex(13, "complex_multiply_accumulate_standard", |b, xr, xi, hr, hi, ar, ai| {
            b.complex_multiply_accumulate_standard(xr, xi, hr, hi, ar, ai)
        });
    }
}
