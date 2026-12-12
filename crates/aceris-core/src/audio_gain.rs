//! Host-side output gain for emulated PCM16 audio (volume and mute settings).

/// Scales interleaved 16-bit samples by a linear gain in `0.0..=1.0`.
///
/// A gain of 1.0 leaves the samples untouched and 0.0 silences them; values
/// outside the range are clamped so a corrupt setting can never amplify.
pub fn apply_gain(samples: &mut [i16], gain: f32) {
    let gain = if gain.is_finite() {
        gain.clamp(0.0, 1.0)
    } else {
        1.0
    };
    if gain >= 1.0 {
        return;
    }
    if gain == 0.0 {
        samples.fill(0);
        return;
    }
    for sample in samples {
        *sample = (f32::from(*sample) * gain).round() as i16;
    }
}

#[cfg(test)]
mod tests {
    use super::apply_gain;

    #[test]
    fn unity_gain_keeps_samples_and_zero_silences_them() {
        let mut samples = [1000, -1000, i16::MAX, i16::MIN];
        apply_gain(&mut samples, 1.0);
        assert_eq!(samples, [1000, -1000, i16::MAX, i16::MIN]);
        apply_gain(&mut samples, 0.0);
        assert_eq!(samples, [0; 4]);
    }

    #[test]
    fn partial_gain_scales_and_out_of_range_values_never_amplify() {
        let mut samples = [1000, -1000, i16::MIN];
        apply_gain(&mut samples, 0.5);
        assert_eq!(samples, [500, -500, -16384]);
        let mut loud = [1000];
        apply_gain(&mut loud, 4.0);
        assert_eq!(loud, [1000]);
        apply_gain(&mut loud, f32::NAN);
        assert_eq!(loud, [1000]);
    }
}
