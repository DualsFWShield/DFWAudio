//! Courbe de volume perceptive (loi de puissance) pour un ressenti fluide
//! à bas volume : évite la chute brutale des derniers pourcents d'un gain linéaire.

/// Exposant de la courbe perceptive (1,0 = linéaire ; ~2,4 ≈ courbe naturelle en dB).
/// À 50 % du curseur : 0,5^2,4 ≈ 0,189 (−14,4 dB) au lieu de −6 dB.
/// À 20 % du curseur : 0,2^2,4 ≈ 0,021 (−33,6 dB).
/// À 10 % du curseur : 0,1^2,4 ≈ 0,004 (−48,0 dB).
pub const PERCEPTUAL_EXPONENT: f32 = 2.4;

/// Convertit une position de curseur master `[0.0 ..= 1.0]` en gain linéaire `[0.0 ..= 1.0]`.
#[inline]
pub fn master_slider_to_gain(slider: f32) -> f32 {
    if !slider.is_finite() || slider <= 0.0 {
        return 0.0;
    }
    slider.clamp(0.0, 1.0).powf(PERCEPTUAL_EXPONENT)
}

/// Convertit une position de curseur de sortie `[0.0 ..= 1.5]` en gain linéaire `[0.0 ..= 1.5]`.
/// - `0.0 ..= 1.0` : courbe perceptive (`s^2.4`, 0 dB à 1.0)
/// - `1.0 ..= 1.5` : boost linéaire continu (`1.0 ..= 1.5`, soit 0 à +3,5 dB)
#[inline]
pub fn output_slider_to_gain(slider: f32) -> f32 {
    if !slider.is_finite() || slider <= 0.0 {
        return 0.0;
    }
    let s = slider.clamp(0.0, 1.5);
    if s <= 1.0 {
        s.powf(PERCEPTUAL_EXPONENT)
    } else {
        s
    }
}

/// Convertit un gain linéaire en dB (`None` si silence absolu).
#[inline]
pub fn gain_to_db(gain: f32) -> Option<f32> {
    if !gain.is_finite() || gain <= 1e-5 {
        None
    } else {
        Some(20.0 * gain.log10())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn master_curve_endpoints_and_monotonicity() {
        assert_eq!(master_slider_to_gain(0.0), 0.0);
        assert_eq!(master_slider_to_gain(-0.5), 0.0);
        assert_eq!(master_slider_to_gain(f32::NAN), 0.0);
        assert!((master_slider_to_gain(1.0) - 1.0).abs() < 1e-6);

        let g50 = master_slider_to_gain(0.5);
        let db50 = gain_to_db(g50).unwrap();
        assert!((db50 + 14.45).abs() < 0.2, "db50={db50}");

        let g10 = master_slider_to_gain(0.1);
        let db10 = gain_to_db(g10).unwrap();
        assert!((db10 + 48.0).abs() < 0.5, "db10={db10}");

        let mut prev = 0.0;
        for i in 1..=20 {
            let g = master_slider_to_gain(i as f32 / 20.0);
            assert!(g > prev);
            prev = g;
        }
    }

    #[test]
    fn output_curve_continuous_at_unity_and_boosts_above() {
        assert_eq!(output_slider_to_gain(0.0), 0.0);
        let just_below = output_slider_to_gain(0.999);
        let unity = output_slider_to_gain(1.0);
        let just_above = output_slider_to_gain(1.001);
        assert!((unity - 1.0).abs() < 1e-6);
        assert!((just_below - unity).abs() < 0.005);
        assert!((just_above - unity).abs() < 0.005);
        assert!((output_slider_to_gain(1.5) - 1.5).abs() < 1e-6);
    }
}
