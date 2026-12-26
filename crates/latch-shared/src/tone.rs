//! How HDR pictures look as SDR. The engine's shader (`hdr.rs`) and everything the app decodes use the
//! same curve, so that an HDR recording shows and exports like the SDR recording of the same game.

/// Diffuse white of HDR games (ITU-R BT.2408).
pub const GAME_WHITE_NITS: f32 = 203.0;
/// Mapped to full white; anything brighter clips.
pub const PEAK_NITS: f32 = 1000.0;
/// Half of the range is left for highlights.
pub const GAME_KNEE: f32 = 0.5;
/// Linear BT.2020 to linear BT.709.
pub const BT2020_TO_BT709: [[f32; 3]; 3] = [
    [1.660491, -0.587641, -0.072850],
    [-0.124550, 1.132900, -0.008349],
    [-0.018151, -0.100579, 1.118730],
];

pub fn pq_to_nits(code: f32) -> f32 {
    let p = code.clamp(0.0, 1.0).powf(1.0 / 78.84375);
    10000.0 * ((p - 0.8359375).max(0.0) / (18.8515625 - 18.6875 * p)).powf(1.0 / 0.1593017578125)
}

/// One HDR10 pixel (PQ codes, BT.2020, 0 to 1) as sRGB codes (0 to 1).
pub fn hdr10_to_srgb(code: [f32; 3]) -> [f32; 3] {
    let nits = code.map(pq_to_nits);
    let mut color = BT2020_TO_BT709.map(|row| {
        let sum: f32 = row.iter().zip(nits).map(|(factor, c)| factor * c).sum();
        sum.max(0.0) / GAME_WHITE_NITS
    });
    let brightest = color.into_iter().fold(0.0, f32::max);
    if brightest > GAME_KNEE {
        let top = (PEAK_NITS / GAME_WHITE_NITS - GAME_KNEE) / (1.0 - GAME_KNEE);
        let t = (brightest - GAME_KNEE) / (1.0 - GAME_KNEE);
        let mapped = GAME_KNEE + (1.0 - GAME_KNEE) * t * (1.0 + t / (top * top)) / (1.0 + t);
        color = color.map(|c| c * mapped.min(1.0) / brightest);
    }
    color.map(|c| {
        let c = c.clamp(0.0, 1.0);
        if c <= 0.0031308 {
            c * 12.92
        } else {
            1.055 * c.powf(1.0 / 2.4) - 0.055
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_brightness() {
        assert!((pq_to_nits(0.508_078) - 100.0).abs() < 0.5);
        assert!((pq_to_nits(0.751_827) - 1000.0).abs() < 2.0);
        let grey = |code: f32| hdr10_to_srgb([code; 3]);
        assert_eq!(grey(0.0), [0.0; 3]);
        assert!(grey(0.751_827).iter().all(|c| *c > 0.995));
        assert!(grey(1.0).iter().all(|c| *c > 0.995));
        // Below the knee light is unchanged: 50 nits is 0.246 of white.
        let expected = 1.055 * (50.0f32 / 203.0).powf(1.0 / 2.4) - 0.055;
        assert!(grey(0.440_282).iter().all(|c| (c - expected).abs() < 0.005));
        // Neutral stays neutral, brighter stays brighter.
        let steps: Vec<_> = (0..=100).map(|step| grey(step as f32 / 100.0)).collect();
        assert!(steps.iter().all(|c| (c[0] - c[2]).abs() < 0.002));
        assert!(steps.windows(2).all(|pair| pair[1][1] >= pair[0][1] - 1e-5));
    }
}
