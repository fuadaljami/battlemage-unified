//! Samplers as the host describes them, from the console's sampler
//! description (`CreateSamplerX`), which names the hardware's sampler
//! fields. (Immediate samplers in shader code come decoded with the
//! translation.)

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;

/// The fields both forms share.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Fields {
    /// Point 0, bilinear 1, anisotropic point 2, anisotropic bilinear 3.
    mag: u32,
    min: u32,
    /// None 0, point 1, linear 2.
    mip: u32,
    /// Plain 0, minimum 1, maximum 2.
    mode: u32,
    /// Host address modes.
    address: [u32; 3],
    anisotropy: u32,
    /// Host comparison function.
    compare: u32,
    min_lod: f32,
    max_lod: f32,
    bias: f32,
    border: [f32; 4],
}

impl Fields {
    fn host(&self) -> D3D12_SAMPLER_DESC {
        self.host_with(crate::host::aniso_point_mip_supported())
    }

    fn host_with(&self, aniso_point_mip: bool) -> D3D12_SAMPLER_DESC {
        let linear = |f: u32| u32::from(f == 1 || f == 3);
        // Anisotropic point with one tap reads one texel: a point sampler.
        // As an anisotropic one the host would smooth it.
        let one_tap = (self.mag == 2 || self.min == 2) && self.anisotropy <= 1;
        let aniso = !one_tap && (self.mag >= 2 || self.min >= 2);
        // The console compares when the instruction says so, with the
        // sampler's function; the host needs a comparison sampler for that.
        // A sampler given a real test (less ... greater-or-equal) is one;
        // never, always and none are plain samplers.
        const LESS: u32 = 2;
        const GREATER_EQUAL: u32 = 7;
        let compares = (LESS..=GREATER_EQUAL).contains(&self.compare);
        let reduction = match self.mode {
            1 => 2,
            2 => 3,
            _ => u32::from(compares),
        };
        let filter = if aniso {
            // D3D12_FILTER_MIN_MAG_ANISOTROPIC_MIP_POINT (0x54) when supported
            // via D3D12_OPTIONS19, else D3D12_FILTER_ANISOTROPIC (0x55).
            if aniso_point_mip && self.mip == 1 {
                0x54
            } else {
                0x55
            }
        } else {
            linear(self.min) << 4 | linear(self.mag) << 2 | u32::from(self.mip == 2)
        };
        // Promote dynamic anisotropic material samplers to 16x (static root
        // samplers and PR #376 PSO blobs are unaffected).
        let max_anisotropy = if aniso {
            if reduction == 0 && self.anisotropy > 1 {
                16
            } else {
                self.anisotropy.clamp(1, 16)
            }
        } else {
            1
        };
        D3D12_SAMPLER_DESC {
            Filter: D3D12_FILTER((reduction << 7 | filter) as i32),
            AddressU: D3D12_TEXTURE_ADDRESS_MODE(self.address[0] as i32),
            AddressV: D3D12_TEXTURE_ADDRESS_MODE(self.address[1] as i32),
            AddressW: D3D12_TEXTURE_ADDRESS_MODE(self.address[2] as i32),
            MipLODBias: self.bias,
            MaxAnisotropy: max_anisotropy,
            ComparisonFunc: D3D12_COMPARISON_FUNC(self.compare.max(1) as i32),
            BorderColor: self.border,
            MinLOD: self.min_lod,
            // Without a mip filter the console samples mip 0 only.
            MaxLOD: if self.mip == 0 {
                self.min_lod
            } else {
                self.max_lod
            },
        }
    }
}

/// Whether `LARP_SAMPLER_LOD_BIAS2` leaves the title's secondary LOD bias on:
/// unset or anything other than `0` / `off` (trimmed, case-insensitive).
fn secondary_bias_enabled(value: Option<&std::ffi::OsStr>) -> bool {
    value
        .and_then(|v| v.to_str())
        .map(str::trim)
        .is_none_or(|v| v != "0" && !v.eq_ignore_ascii_case("off"))
}

/// The title's secondary level bias (word 12) is added to the host sampler;
/// on by default, `LARP_SAMPLER_LOD_BIAS2=0` (or `off`) leaves it out.
fn secondary_bias_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = secondary_bias_enabled(std::env::var_os("LARP_SAMPLER_LOD_BIAS2").as_deref());
        tracing::info!(
            on,
            "samplers: secondary level bias (LARP_SAMPLER_LOD_BIAS2=0/off turns it off)"
        );
        on
    })
}

/// Logs the first 16 distinct pairs of the title's two level biases with
/// what the host takes for them (only while the secondary bias is on).
fn note_bias(first: f32, second: f32, host: f32) {
    static FULL: AtomicBool = AtomicBool::new(false);
    static SEEN: Mutex<Vec<(u32, u32)>> = Mutex::new(Vec::new());
    if FULL.load(Relaxed) {
        return;
    }
    let key = (first.to_bits(), second.to_bits());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if seen.contains(&key) {
        return;
    }
    seen.push(key);
    FULL.store(seen.len() >= 16, Relaxed);
    tracing::info!(
        first,
        second,
        host,
        "samplers: title level bias pair (second is the title's secondary bias)"
    );
}

/// Automatic `+1.0` bias clamp applied only when XeSS is actively upscaling
/// (`scale < 1.0`) and `LARP_MIP_BIAS` is off.
fn level_bias_add(xess_upscaling: bool, mip_bias_off: bool) -> f32 {
    if xess_upscaling && mip_bias_off {
        1.0
    } else {
        0.0
    }
}

/// The host's level bias for the console description's two, its LOD bias
/// (word 11) and its secondary LOD bias (word 12): their sum, within what
/// the host takes. `add` levels are taken off a negative secondary bias,
/// clamped at zero so positive secondary biases are never shifted.
///
/// The console's sampler has both: `LOD_BIAS` (signed 5.8) and
/// `LOD_BIAS_SEC` (signed 1.4), each added to the computed level. The
/// second holds no more than -2 to 1.9375, so a larger one stops there as
/// the hardware's field does. A word that is no number is no bias.
fn level_bias(first: f32, second: f32, add: f32) -> f32 {
    /// `LOD_BIAS_SEC`'s range: six bits, four of them fraction.
    const SECOND: (f32, f32) = (-2.0, 31.0 / 16.0);
    let number = |v: f32| if v.is_finite() { v } else { 0.0 };
    let second = number(second);
    // Apply `add` before clamping to `SECOND` so scales below 0.5 (e.g.
    // Ultra Performance -2.585 + 1.0 -> -1.585) do not clamp to -1.0.
    let second = if second < 0.0 {
        (second + add).min(0.0)
    } else {
        second
    }
    .clamp(SECOND.0, SECOND.1);
    (number(first) + second).clamp(D3D12_MIP_LOD_BIAS_MIN, D3D12_MIP_LOD_BIAS_MAX)
}

/// Whether [`console`] applies the title's negative secondary LOD bias
/// (`words[12] < 0.0`), so `crate::mip_bias` avoids double-biasing under
/// `LARP_MIP_BIAS=auto` / `auto-soft`.
fn takes_upscaler_bias_with(words: &[u32; 27], enabled: bool) -> bool {
    let second = f32::from_bits(words[12]);
    enabled && second.is_finite() && second < 0.0
}

pub(crate) fn takes_upscaler_bias(words: &[u32; 27]) -> bool {
    takes_upscaler_bias_with(words, secondary_bias_on())
}

/// Applies [`level_bias`] when `enabled`, or returns `first` bit-for-bit when
/// `LARP_SAMPLER_LOD_BIAS2` is off.
fn level_bias_with(first: f32, second: f32, enabled: bool, add: f32) -> f32 {
    if enabled {
        level_bias(first, second, add)
    } else {
        first
    }
}

/// The console's sampler description (27 words): flags, magnification,
/// minification, mip and depth filters, filter mode, three address modes,
/// minimum and maximum LOD, LOD bias, secondary bias, anisotropy, its bias
/// and threshold, comparison, border color, then tuning words.
pub(crate) fn console(words: &[u32; 27]) -> D3D12_SAMPLER_DESC {
    let f = |i: usize| f32::from_bits(words[i]);
    let enabled = secondary_bias_on();
    let add = level_bias_add(crate::mip_bias::xess_upscaling(), crate::mip_bias::is_off());
    let bias = level_bias_with(f(11), f(12), enabled, add);
    if enabled {
        note_bias(f(11), f(12), bias);
    }
    Fields {
        mag: words[1],
        min: words[2],
        mip: words[3],
        mode: words[5],
        address: [words[6], words[7], words[8]],
        min_lod: f(9),
        max_lod: f(10),
        bias,
        anisotropy: words[13],
        compare: words[16],
        border: [f(17), f(18), f(19), f(20)],
    }
    .host()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn level_bias_sums_primary_and_secondary() {
        assert_eq!(level_bias(0.0, -1.585, 0.0), -1.585);
        assert_eq!(level_bias(-0.5, -1.0, 0.0), -1.5);
    }

    #[test]
    fn level_bias_clamps_secondary_to_signed_1_4_range() {
        assert_eq!(level_bias(0.0, -5.0, 0.0), -2.0);
        assert_eq!(level_bias(0.0, 4.0, 0.0), 31.0 / 16.0);
        assert_eq!(level_bias(-1.0, -5.0, 0.0), -3.0);
        assert_eq!(level_bias(1.0, 4.0, 0.0), 1.0 + 1.9375);
    }

    #[test]
    fn level_bias_clamps_sum_to_d3d12_limits() {
        assert_eq!(
            level_bias(D3D12_MIP_LOD_BIAS_MIN, -2.0, 0.0),
            D3D12_MIP_LOD_BIAS_MIN
        );
        assert_eq!(
            level_bias(D3D12_MIP_LOD_BIAS_MAX, 1.5, 0.0),
            D3D12_MIP_LOD_BIAS_MAX
        );
        assert_eq!(level_bias(-100.0, -2.0, 0.0), D3D12_MIP_LOD_BIAS_MIN);
        assert_eq!(level_bias(100.0, 1.9375, 0.0), D3D12_MIP_LOD_BIAS_MAX);
    }

    #[test]
    fn level_bias_treats_non_finite_as_zero() {
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(level_bias(bad, -1.25, 0.0), -1.25);
            assert_eq!(level_bias(-0.75, bad, 0.0), -0.75);
            assert_eq!(level_bias(bad, bad, 0.0), 0.0);
        }
    }

    #[test]
    fn level_bias_xess_add_matrix() {
        // Only XeSS with scale < 1.0 and LARP_MIP_BIAS off gets +1.0.
        assert_eq!(level_bias_add(true, true), 1.0);
        assert_eq!(level_bias_add(true, false), 0.0);
        assert_eq!(level_bias_add(false, true), 0.0);
        assert_eq!(level_bias_add(false, false), 0.0);
        // Clamps negative secondary bias toward 0.0 without shifting positive biases.
        assert_eq!(level_bias(0.0, -2.0, 1.0), -1.0);
        assert_eq!(level_bias(0.0, -0.5, 1.0), 0.0);
        assert_eq!(level_bias(0.25, 0.5, 1.0), 0.75);
        // `+ add` happens before clamping to SECOND (-2.0, 31/16):
        // -5.0 + 1.0 = -4.0 -> clamped to -2.0; 0.5 + (-2.0) = -1.5.
        assert_eq!(level_bias(0.5, -5.0, 1.0), -1.5);
        // Ultra Performance (-2.585 + 1.0 = -1.585, not clamped to -1.0).
        assert!((level_bias(0.0, -2.585, 1.0) - -1.585).abs() < 1e-6);
    }

    #[test]
    fn takes_upscaler_bias_checks_enabled_and_negative_finite_word_12() {
        let mut words = [0u32; 27];
        words[12] = (-1.585f32).to_bits();
        assert!(takes_upscaler_bias_with(&words, true));
        assert!(!takes_upscaler_bias_with(&words, false));
        for non_upscaler in [0.0f32, 0.5, f32::NAN, f32::NEG_INFINITY, f32::INFINITY] {
            words[12] = non_upscaler.to_bits();
            assert!(!takes_upscaler_bias_with(&words, true), "{non_upscaler:?}");
        }
    }

    #[test]
    fn one_tap_options19_and_aniso16_material_sampler_decoding() {
        let fields = |mag, min, mip, anisotropy, compare, mode| Fields {
            mag,
            min,
            mip,
            mode,
            address: [1, 1, 1],
            anisotropy,
            compare,
            min_lod: 0.0,
            max_lod: 12.0,
            bias: 0.0,
            border: [0.0; 4],
        };

        // `one_tap`: (mag==2 || min==2) && anisotropy<=1 avoids promoting to 0x55.
        for aniso in [0, 1] {
            let p = fields(2, 2, 1, aniso, 1, 0).host_with(true);
            assert_eq!(p.Filter, D3D12_FILTER_MIN_MAG_MIP_POINT);
            assert_eq!(p.MaxAnisotropy, 1);
            let p_lin_mip = fields(2, 2, 2, aniso, 1, 0).host_with(false);
            assert_eq!(p_lin_mip.Filter.0, 0x01);
            assert_eq!(p_lin_mip.MaxAnisotropy, 1);
            // Mixed point-aniso + linear with anisotropy <= 1 must stay non-aniso.
            let min_pt_mag_lin = fields(3, 2, 1, aniso, 1, 0).host_with(true);
            assert_eq!(min_pt_mag_lin.Filter, D3D12_FILTER_MIN_POINT_MAG_LINEAR_MIP_POINT);
            assert_eq!(min_pt_mag_lin.MaxAnisotropy, 1);
            let min_lin_mag_pt = fields(2, 3, 2, aniso, 1, 0).host_with(false);
            assert_eq!(min_lin_mag_pt.Filter, D3D12_FILTER_MIN_LINEAR_MAG_POINT_MIP_LINEAR);
            assert_eq!(min_lin_mag_pt.MaxAnisotropy, 1);
        }
        // Mixed point-aniso + linear with anisotropy > 1 still uses anisotropic filtering.
        let mixed_aniso = fields(3, 2, 2, 4, 1, 0).host_with(true);
        assert_eq!(mixed_aniso.Filter, D3D12_FILTER_ANISOTROPIC);
        assert_eq!(mixed_aniso.MaxAnisotropy, 16);

        // `D3D12_OPTIONS19` selects 0x54 for point-mip anisotropic samplers when supported.
        let aniso_point = fields(3, 3, 1, 4, 1, 0).host_with(true);
        assert_eq!(aniso_point.Filter, D3D12_FILTER_MIN_MAG_ANISOTROPIC_MIP_POINT);
        assert_eq!(aniso_point.MaxAnisotropy, 16);

        let aniso_point_fallback = fields(3, 3, 1, 4, 1, 0).host_with(false);
        assert_eq!(aniso_point_fallback.Filter, D3D12_FILTER_ANISOTROPIC);
        assert_eq!(aniso_point_fallback.MaxAnisotropy, 16);

        // Linear mip always stays 0x55 and promotes dynamic material aniso > 1 to 16x.
        let aniso_lin = fields(3, 3, 2, 2, 1, 0).host_with(true);
        assert_eq!(aniso_lin.Filter, D3D12_FILTER_ANISOTROPIC);
        assert_eq!(aniso_lin.MaxAnisotropy, 16);

        // Aniso with anisotropy == 1 (e.g. mag=3, min=3, aniso=1) stays 1x.
        let aniso_one = fields(3, 3, 2, 1, 1, 0).host_with(false);
        assert_eq!(aniso_one.Filter, D3D12_FILTER_ANISOTROPIC);
        assert_eq!(aniso_one.MaxAnisotropy, 1);

        // Comparison and min/max reduction anisotropic samplers keep title anisotropy.
        let cmp = fields(3, 3, 2, 4, 4, 0).host_with(true);
        assert_eq!(cmp.Filter, D3D12_FILTER_COMPARISON_ANISOTROPIC);
        assert_eq!(cmp.MaxAnisotropy, 4);
        let red = fields(3, 3, 1, 4, 1, 1).host_with(true);
        assert_eq!(red.Filter, D3D12_FILTER_MINIMUM_MIN_MAG_ANISOTROPIC_MIP_POINT);
        assert_eq!(red.MaxAnisotropy, 4);

        // Non-anisotropic bilinear stays untouched with MaxAnisotropy = 1.
        let bilin = fields(1, 1, 2, 8, 1, 0).host_with(true);
        assert_eq!(bilin.Filter, D3D12_FILTER_MIN_MAG_MIP_LINEAR);
        assert_eq!(bilin.MaxAnisotropy, 1);
    }

    #[test]
    fn console_propagates_secondary_bias_to_mip_lod_bias() {
        let mut words = [0u32; 27];
        words[11] = (-0.5f32).to_bits();
        words[12] = (-1.585f32).to_bits();
        let desc = console(&words);
        assert_eq!(desc.MipLODBias, -0.5 + -1.585);

        words[11] = f32::NAN.to_bits();
        words[12] = (-1.585f32).to_bits();
        let desc = console(&words);
        assert!(desc.MipLODBias.is_finite());
        assert_eq!(desc.MipLODBias, -1.585);

        words[11] = 0.0f32.to_bits();
        words[12] = f32::INFINITY.to_bits();
        let desc = console(&words);
        assert!(desc.MipLODBias.is_finite());
        assert_eq!(desc.MipLODBias, 0.0);
    }

    #[test]
    fn secondary_bias_flag_defaults_on_and_honors_zero_or_off() {
        use std::ffi::OsStr;
        assert!(secondary_bias_enabled(None));
        for on in ["1", "on", "ON", "", "true"] {
            assert!(secondary_bias_enabled(Some(OsStr::new(on))), "{on:?}");
        }
        for off in ["0", "off", "OFF", "Off", " 0 ", "off\r\n"] {
            assert!(!secondary_bias_enabled(Some(OsStr::new(off))), "{off:?}");
        }
    }

    #[test]
    fn level_bias_with_enabled_vs_disabled_preserves_word_11() {
        assert_eq!(level_bias_with(0.25, -1.5, true, 0.0), -1.25);
        assert_eq!(level_bias_with(0.25, -1.5, true, 1.0), -0.25);
        assert_eq!(level_bias_with(0.25, -1.5, false, 1.0), 0.25);
        assert_eq!(
            level_bias_with(-0.0f32, -2.0, false, 1.0).to_bits(),
            (-0.0f32).to_bits()
        );
        assert_eq!(level_bias_with(0.5, f32::NAN, false, 1.0), 0.5);
        assert!(level_bias_with(f32::NAN, -1.0, false, 1.0).is_nan());
    }
}
