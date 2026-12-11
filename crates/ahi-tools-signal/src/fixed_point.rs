//! Fixed-point quantization, worst-case L1 bit-growth, and FIR frequency-response
//! error analysis (`check_fixed_point`).

use std::f64::consts::PI;

use serde::{Deserialize, Serialize};

use crate::SignalError;

/// Request parameters for fixed-point FIR / linear datapath verification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FixedPointRequest {
    pub input_int_bits: u8,
    pub input_frac_bits: u8,
    pub signed: bool,
    pub coeff_int_bits: u8,
    pub coeff_frac_bits: u8,
    pub coeffs: Vec<f64>,
    pub out_int_bits: u8,
    pub out_frac_bits: u8,
    #[serde(default)]
    pub eval_bins: Option<usize>,
}

/// Structured fixed-point quantization and bit-growth report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FixedPointReport {
    pub tap_count: usize,
    pub l1_gain: f64,
    pub l2_gain: f64,
    pub dc_gain_float: f64,
    pub dc_gain_quant: f64,
    pub worst_case_output_mag: f64,
    pub guard_bits_required: u8,
    pub required_out_int_bits: u8,
    pub overflow_risk: bool,
    pub quantized_coeffs_int: Vec<i64>,
    pub max_coeff_err: f64,
    pub rms_coeff_err: f64,
    pub out_quant_noise_floor_dbfs: f64,
    pub max_freq_mag_delta_db: f64,
    pub rms_freq_mag_delta_db: f64,
    pub worst_norm_freq: f64,
}

/// Evaluate worst-case bit growth, coefficient quantization error, and frequency
/// response deviation for a fixed-point FIR filter.
pub fn check_fixed_point(req: &FixedPointRequest) -> Result<FixedPointReport, SignalError> {
    if req.coeffs.is_empty() || req.coeffs.len() > 4096 {
        return Err(SignalError::new("coeffs must contain 1 to 4096 taps"));
    }
    if req.coeffs.iter().any(|c| !c.is_finite()) {
        return Err(SignalError::new("all coefficients must be finite numbers"));
    }
    for (label, bits) in [
        ("input_int_bits", req.input_int_bits),
        ("input_frac_bits", req.input_frac_bits),
        ("coeff_int_bits", req.coeff_int_bits),
        ("coeff_frac_bits", req.coeff_frac_bits),
        ("out_int_bits", req.out_int_bits),
        ("out_frac_bits", req.out_frac_bits),
    ] {
        if bits > 48 {
            return Err(SignalError::new(format!("{label} must be at most 48")));
        }
    }
    let coeff_total = (req.coeff_int_bits as u32) + (req.coeff_frac_bits as u32);
    if coeff_total == 0 || coeff_total > 62 {
        return Err(SignalError::new(
            "coeff_int_bits + coeff_frac_bits must be between 1 and 62",
        ));
    }

    let coeff_scale = 2_f64.powi(req.coeff_frac_bits as i32);
    let min_int: i64 = -(1_i64 << (coeff_total - 1));
    let max_int: i64 = (1_i64 << (coeff_total - 1)) - 1;

    let mut quantized_int = Vec::with_capacity(req.coeffs.len());
    let mut quantized_f64 = Vec::with_capacity(req.coeffs.len());
    let mut l1_gain = 0.0_f64;
    let mut l2_sq = 0.0_f64;
    let mut dc_float = 0.0_f64;
    let mut dc_quant = 0.0_f64;
    let mut max_coeff_err = 0.0_f64;
    let mut err_sq_sum = 0.0_f64;

    for &h in &req.coeffs {
        l1_gain += h.abs();
        l2_sq += h * h;
        dc_float += h;

        let scaled = (h * coeff_scale).round();
        let clamped = (scaled as i64).clamp(min_int, max_int);
        let q = (clamped as f64) / coeff_scale;
        quantized_int.push(clamped);
        quantized_f64.push(q);
        dc_quant += q;

        let err = (q - h).abs();
        if err > max_coeff_err {
            max_coeff_err = err;
        }
        err_sq_sum += err * err;
    }

    let rms_coeff_err = (err_sq_sum / req.coeffs.len() as f64).sqrt();
    let max_in_mag = if req.signed {
        2_f64.powi(req.input_int_bits.saturating_sub(1) as i32)
    } else {
        2_f64.powi(req.input_int_bits as i32) - 2_f64.powi(-(req.input_frac_bits as i32))
    };
    let worst_case_output_mag = max_in_mag * l1_gain;

    let guard_bits_required = if l1_gain <= 1.0 {
        0
    } else {
        l1_gain.log2().ceil().clamp(0.0, 48.0) as u8
    };
    let required_out_int_bits = if worst_case_output_mag <= 0.0 {
        u8::from(req.signed)
    } else {
        let mag_bits = worst_case_output_mag.log2().ceil().max(0.0) as u8;
        mag_bits.saturating_add(u8::from(req.signed)).min(63)
    };
    let overflow_risk = required_out_int_bits > req.out_int_bits;

    let out_total_bits = (req.out_int_bits as f64) + (req.out_frac_bits as f64);
    let out_quant_noise_floor_dbfs = -(6.0206 * out_total_bits + 1.76);

    // Evaluate DTFT magnitude delta across normalized frequencies [0, 0.5].
    let eval_bins = req.eval_bins.unwrap_or(256).clamp(16, 2048);
    let mut max_delta_db = 0.0_f64;
    let mut delta_sq_sum = 0.0_f64;
    let mut worst_norm_freq = 0.0_f64;
    for b in 0..=eval_bins {
        let norm_f = 0.5 * (b as f64) / (eval_bins as f64);
        let omega = 2.0 * PI * norm_f;
        let (mut fr, mut fi) = (0.0_f64, 0.0_f64);
        let (mut qr, mut qi) = (0.0_f64, 0.0_f64);
        for (k, (&hf, &hq)) in req.coeffs.iter().zip(&quantized_f64).enumerate() {
            let phase = -omega * (k as f64);
            let (s, c) = phase.sin_cos();
            fr += hf * c;
            fi += hf * s;
            qr += hq * c;
            qi += hq * s;
        }
        let mag_f = (fr * fr + fi * fi).sqrt().max(1e-12);
        let mag_q = (qr * qr + qi * qi).sqrt().max(1e-12);
        let delta_db = (20.0 * mag_q.log10() - 20.0 * mag_f.log10()).abs();
        delta_sq_sum += delta_db * delta_db;
        if delta_db > max_delta_db {
            max_delta_db = delta_db;
            worst_norm_freq = norm_f;
        }
    }
    let rms_delta_db = (delta_sq_sum / ((eval_bins + 1) as f64)).sqrt();

    Ok(FixedPointReport {
        tap_count: req.coeffs.len(),
        l1_gain,
        l2_gain: l2_sq.sqrt(),
        dc_gain_float: dc_float,
        dc_gain_quant: dc_quant,
        worst_case_output_mag,
        guard_bits_required,
        required_out_int_bits,
        overflow_risk,
        quantized_coeffs_int: quantized_int,
        max_coeff_err,
        rms_coeff_err,
        out_quant_noise_floor_dbfs,
        max_freq_mag_delta_db: max_delta_db,
        rms_freq_mag_delta_db: rms_delta_db,
        worst_norm_freq,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moving_average_quantization_and_bit_growth() {
        let req = FixedPointRequest {
            input_int_bits: 1,
            input_frac_bits: 15,
            signed: true,
            coeff_int_bits: 1,
            coeff_frac_bits: 15,
            coeffs: vec![0.5, 0.5, 0.5, 0.5], // L1 = 2.0 -> 1 guard bit needed
            out_int_bits: 1,
            out_frac_bits: 15,
            eval_bins: Some(64),
        };
        let report = check_fixed_point(&req).unwrap();
        assert!((report.l1_gain - 2.0).abs() < 1e-12);
        assert_eq!(report.guard_bits_required, 1);
        assert_eq!(report.required_out_int_bits, 2);
        assert!(report.overflow_risk);
        assert_eq!(report.quantized_coeffs_int, vec![16384; 4]);
        assert!(report.max_coeff_err < 1e-12);
        assert!(report.max_freq_mag_delta_db < 1e-9);
    }
}
