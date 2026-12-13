//! Signal statistics, golden-vs-candidate alignment/SQNR/EVM, and Hann-windowed
//! radix-2 FFT peak / SFDR / SINAD analysis.

use std::f64::consts::PI;

use serde::{Deserialize, Serialize};

use crate::{Complex, SampleSeries, SignalError};

/// Summary statistics for a real or complex sample stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatsReport {
    pub count: usize,
    pub is_complex: bool,
    pub finite_count: usize,
    pub nan_or_inf_count: usize,
    pub min_re: f64,
    pub max_re: f64,
    pub mean_re: f64,
    pub mean_im: f64,
    pub dc_magnitude: f64,
    pub rms: f64,
    pub peak: f64,
    pub papr_db: Option<f64>,
    pub saturated_count: Option<usize>,
}

/// First sample index where candidate diverges from golden beyond tolerance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SampleViolation {
    pub golden_index: usize,
    pub candidate_index: usize,
    pub golden_re: f64,
    pub golden_im: f64,
    pub candidate_re: f64,
    pub candidate_im: f64,
    pub abs_err: f64,
}

/// Alignment and error metrics comparing a golden reference to a candidate stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompareReport {
    pub best_lag: isize,
    pub aligned_count: usize,
    pub max_abs_err: f64,
    pub rms_err: f64,
    pub sqnr_db: Option<f64>,
    pub evm_percent: Option<f64>,
    pub exceeds_tol_count: usize,
    pub first_violation: Option<SampleViolation>,
}

/// One spectral peak in an FFT report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FftPeak {
    pub bin: usize,
    pub freq_hz: f64,
    pub power_dbfs: f64,
}

/// Spectral peak, SFDR, and SINAD summary from a Hann-windowed radix-2 FFT.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FftReport {
    pub nfft: usize,
    pub is_complex: bool,
    pub sample_rate_hz: f64,
    pub bin_resolution_hz: f64,
    pub dc_power_dbfs: f64,
    pub fundamental: Option<FftPeak>,
    pub sfdr_db: Option<f64>,
    pub sinad_db: Option<f64>,
    pub top_peaks: Vec<FftPeak>,
}

/// Compute summary statistics over `series`. If `full_scale` is provided and positive,
/// counts samples whose real or imaginary magnitude meets or exceeds `full_scale`.
pub fn compute_stats(
    series: &SampleSeries,
    full_scale: Option<f64>,
) -> Result<StatsReport, SignalError> {
    if series.samples.is_empty() {
        return Err(SignalError::new("sample series is empty"));
    }
    if let Some(fs) = full_scale {
        if !fs.is_finite() || fs <= 0.0 {
            return Err(SignalError::new(
                "full_scale must be a finite positive number",
            ));
        }
    }

    let mut finite_count = 0usize;
    let mut nan_or_inf_count = 0usize;
    let mut min_re = f64::INFINITY;
    let mut max_re = f64::NEG_INFINITY;
    let mut sum_re = 0.0_f64;
    let mut sum_im = 0.0_f64;
    let mut sum_power = 0.0_f64;
    let mut peak_sq = 0.0_f64;
    let mut saturated = 0usize;

    for &s in &series.samples {
        if !s.is_finite() {
            nan_or_inf_count += 1;
            continue;
        }
        finite_count += 1;
        min_re = min_re.min(s.re);
        max_re = max_re.max(s.re);
        sum_re += s.re;
        sum_im += s.im;
        let p = s.norm_sq();
        sum_power += p;
        if p > peak_sq {
            peak_sq = p;
        }
        if let Some(fs) = full_scale {
            if s.re.abs() >= fs || (series.is_complex && s.im.abs() >= fs) {
                saturated += 1;
            }
        }
    }

    if finite_count == 0 {
        return Err(SignalError::new("sample series contains no finite samples"));
    }

    let mean_re = sum_re / finite_count as f64;
    let mean_im = sum_im / finite_count as f64;
    let dc_magnitude = (mean_re * mean_re + mean_im * mean_im).sqrt();
    let mean_power = sum_power / finite_count as f64;
    let rms = mean_power.sqrt();
    let peak = peak_sq.sqrt();
    let papr_db = if mean_power > 0.0 && peak_sq > 0.0 {
        Some(10.0 * (peak_sq / mean_power).log10())
    } else {
        None
    };

    Ok(StatsReport {
        count: series.samples.len(),
        is_complex: series.is_complex,
        finite_count,
        nan_or_inf_count,
        min_re,
        max_re,
        mean_re,
        mean_im,
        dc_magnitude,
        rms,
        peak,
        papr_db,
        saturated_count: full_scale.map(|_| saturated),
    })
}

/// Align `candidate` against `golden` over integer lags `-max_lag..=max_lag`
/// (where `candidate[i + lag]` aligns with `golden[i]`), then compute max abs
/// error, RMS error, SQNR (dB), EVM (%), and the first sample exceeding `tol`.
pub fn compare_golden(
    golden: &[Complex],
    candidate: &[Complex],
    max_lag: usize,
    tol: f64,
) -> Result<CompareReport, SignalError> {
    if golden.is_empty() || candidate.is_empty() {
        return Err(SignalError::new(
            "golden and candidate sample arrays must both be non-empty",
        ));
    }
    if !tol.is_finite() || tol < 0.0 {
        return Err(SignalError::new(
            "tolerance must be finite and non-negative",
        ));
    }
    let max_lag = max_lag.min(4096);

    // Choose the lag maximizing in-phase real cross-correlation Re(sum g * conj(c))
    // across the overlapping region (preferring smaller |lag| on ties). Using the
    // unnormalized in-phase inner product prevents short-overlap coincidences and
    // 90/180-degree phase rotations from outscoring the true alignment.
    let mut best_lag: isize = 0;
    let mut best_score = f64::NEG_INFINITY;
    let max_lag_i = max_lag as isize;
    for lag in -max_lag_i..=max_lag_i {
        let (g_start, c_start, len) = overlap(golden.len(), candidate.len(), lag);
        if len == 0 {
            continue;
        }
        // Bound the correlation scan for huge arrays while still being exact on typical buffers.
        let step_len = len.min(65_536);
        let mut acc_re = 0.0_f64;
        for i in 0..step_len {
            let g = golden[g_start + i];
            let c = candidate[c_start + i];
            if !g.is_finite() || !c.is_finite() {
                continue;
            }
            acc_re += g.re * c.re + g.im * c.im;
        }
        if acc_re > best_score + 1e-12
            || ((acc_re - best_score).abs() <= 1e-12 && lag.abs() < best_lag.abs())
        {
            best_score = acc_re;
            best_lag = lag;
        }
    }

    let (g_start, c_start, len) = overlap(golden.len(), candidate.len(), best_lag);
    if len == 0 {
        return Err(SignalError::new("no overlapping samples after alignment"));
    }

    let mut max_abs_err = 0.0_f64;
    let mut err_pow = 0.0_f64;
    let mut sig_pow = 0.0_f64;
    let mut aligned_count = 0usize;
    let mut exceeds_tol_count = 0usize;
    let mut first_violation = None;

    for i in 0..len {
        let g_idx = g_start + i;
        let c_idx = c_start + i;
        let g = golden[g_idx];
        let c = candidate[c_idx];
        if !g.is_finite() || !c.is_finite() {
            exceeds_tol_count += 1;
            if first_violation.is_none() {
                first_violation = Some(SampleViolation {
                    golden_index: g_idx,
                    candidate_index: c_idx,
                    golden_re: g.re,
                    golden_im: g.im,
                    candidate_re: c.re,
                    candidate_im: c.im,
                    abs_err: f64::NAN,
                });
            }
            continue;
        }
        aligned_count += 1;
        let diff = c - g;
        let d_sq = diff.norm_sq();
        let d = d_sq.sqrt();
        if d > max_abs_err {
            max_abs_err = d;
        }
        err_pow += d_sq;
        sig_pow += g.norm_sq();
        if d > tol {
            exceeds_tol_count += 1;
            if first_violation.is_none() {
                first_violation = Some(SampleViolation {
                    golden_index: g_idx,
                    candidate_index: c_idx,
                    golden_re: g.re,
                    golden_im: g.im,
                    candidate_re: c.re,
                    candidate_im: c.im,
                    abs_err: d,
                });
            }
        }
    }

    if aligned_count == 0 {
        return Err(SignalError::new("no finite aligned sample pairs"));
    }

    let rms_err = (err_pow / aligned_count as f64).sqrt();
    let sqnr_db = if sig_pow > 0.0 && err_pow > 0.0 {
        Some(10.0 * (sig_pow / err_pow).log10())
    } else if sig_pow > 0.0 && err_pow == 0.0 {
        Some(f64::INFINITY)
    } else {
        None
    };
    let evm_percent = if sig_pow > 0.0 {
        Some(100.0 * (err_pow / sig_pow).sqrt())
    } else {
        None
    };

    Ok(CompareReport {
        best_lag,
        aligned_count,
        max_abs_err,
        rms_err,
        sqnr_db: sqnr_db.filter(|v| v.is_finite()),
        evm_percent,
        exceeds_tol_count,
        first_violation,
    })
}

fn overlap(g_len: usize, c_len: usize, lag: isize) -> (usize, usize, usize) {
    if lag >= 0 {
        let shift = lag as usize;
        if shift >= c_len {
            return (0, 0, 0);
        }
        (0, shift, g_len.min(c_len - shift))
    } else {
        let shift = (-lag) as usize;
        if shift >= g_len {
            return (0, 0, 0);
        }
        (shift, 0, (g_len - shift).min(c_len))
    }
}

/// Compute a pure-Rust radix-2 Cooley-Tukey FFT in place (`buf.len()` must be a power of 2).
pub fn fft_in_place(buf: &mut [Complex]) -> Result<(), SignalError> {
    let n = buf.len();
    if n == 0 || !n.is_power_of_two() {
        return Err(SignalError::new("FFT length must be a power of two"));
    }
    // Bit-reversal permutation.
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            buf.swap(i, j);
        }
    }

    let mut len = 2usize;
    let mut twiddles = Vec::with_capacity(n >> 1);
    while len <= n {
        let half = len >> 1;
        let angle_step = -2.0 * PI / (len as f64);
        // Precompute stage twiddles once per stage (n/2 sin_cos calls total
        // instead of n/2 * log2(n) separate cos + sin calls).
        twiddles.clear();
        for k in 0..half {
            let (sin, cos) = (angle_step * (k as f64)).sin_cos();
            twiddles.push(Complex::new(cos, sin));
        }
        for start in (0..n).step_by(len) {
            for (k, &twiddle) in twiddles.iter().enumerate() {
                let u = buf[start + k];
                let v = buf[start + k + half] * twiddle;
                buf[start + k] = u + v;
                buf[start + k + half] = u - v;
            }
        }
        len <<= 1;
    }
    Ok(())
}

/// Analyze spectral peaks, SFDR, and SINAD using a Hann-windowed radix-2 FFT.
pub fn fft_peaks(
    series: &SampleSeries,
    sample_rate_hz: f64,
    nfft: Option<usize>,
    top_k: usize,
) -> Result<FftReport, SignalError> {
    if series.samples.is_empty() {
        return Err(SignalError::new("sample series is empty"));
    }
    if !sample_rate_hz.is_finite() || sample_rate_hz <= 0.0 {
        return Err(SignalError::new(
            "sample_rate_hz must be a finite positive number",
        ));
    }
    let n = match nfft {
        Some(n) => {
            if !(16..=65_536).contains(&n) || !n.is_power_of_two() {
                return Err(SignalError::new(
                    "nfft must be a power of two between 16 and 65536",
                ));
            }
            n
        }
        None => {
            let cap = series.samples.len().clamp(16, 65_536);
            // Largest power of two <= cap.
            1usize << (usize::BITS - 1 - cap.leading_zeros())
        }
    };
    let top_k = top_k.clamp(1, 32);

    // Apply Hann window and copy into FFT buffer.
    let mut buf = vec![Complex::ZERO; n];
    let mut win_sum = 0.0_f64;
    let take = series.samples.len().min(n);
    for (i, slot) in buf.iter_mut().enumerate() {
        let w = 0.5 * (1.0 - (2.0 * PI * (i as f64) / (n as f64)).cos());
        win_sum += w;
        if i < take && series.samples[i].is_finite() {
            *slot = Complex::new(series.samples[i].re * w, series.samples[i].im * w);
        }
    }
    fft_in_place(&mut buf)?;

    let bin_res = sample_rate_hz / (n as f64);
    let coherent_norm = win_sum.max(1e-12);
    let to_db = |mag: f64| -> f64 { 20.0 * mag.max(1e-15).log10() };

    let dc_power_dbfs = to_db(buf[0].norm() / coherent_norm);

    let bin_limit = if series.is_complex { n } else { n / 2 + 1 };
    let mut bin_powers: Vec<(usize, f64, f64)> = Vec::with_capacity(bin_limit);
    for (bin, &val) in buf.iter().enumerate().take(bin_limit) {
        let scale = if !series.is_complex && bin > 0 && bin < n / 2 {
            2.0
        } else {
            1.0
        };
        let mag = (val.norm() * scale) / coherent_norm;
        let power = mag * mag;
        let freq = if series.is_complex && bin >= n / 2 {
            ((bin as isize) - (n as isize)) as f64 * bin_res
        } else {
            (bin as f64) * bin_res
        };
        bin_powers.push((bin, freq, power));
    }

    // Fundamental is the strongest non-DC bin (skipping bin 0 and ±1 DC leakage).
    let fundamental_entry = bin_powers
        .iter()
        .copied()
        .filter(|&(bin, _, _)| bin >= 2 && (!series.is_complex || bin <= n - 2))
        .max_by(|a, b| a.2.total_cmp(&b.2));

    let fundamental = fundamental_entry.map(|(bin, freq_hz, power)| FftPeak {
        bin,
        freq_hz,
        power_dbfs: to_db(power.sqrt()),
    });

    let mut sfdr_db = None;
    let mut sinad_db = None;
    if let Some((fund_bin, _, fund_pow)) = fundamental_entry {
        if fund_pow > 0.0 {
            let bin_dist = |a: usize, b: usize| -> usize {
                let d = a.abs_diff(b);
                if series.is_complex {
                    d.min(n - d)
                } else {
                    d
                }
            };
            let mut sig_pow = 0.0_f64;
            let mut noise_pow = 0.0_f64;
            let mut max_spur_pow = 0.0_f64;
            for &(bin, _, p) in &bin_powers {
                if bin == 0 || bin == 1 || (series.is_complex && bin == n - 1) {
                    continue;
                }
                if bin_dist(bin, fund_bin) <= 2 {
                    sig_pow += p;
                } else {
                    noise_pow += p;
                    if p > max_spur_pow {
                        max_spur_pow = p;
                    }
                }
            }
            if max_spur_pow > 0.0 {
                sfdr_db = Some(10.0 * (fund_pow / max_spur_pow).log10());
            }
            if noise_pow > 0.0 && sig_pow > 0.0 {
                sinad_db = Some(10.0 * (sig_pow / noise_pow).log10());
            }
        }
    }

    // Local peak detection across non-DC bins, falling back to top bins.
    let mut peaks: Vec<FftPeak> = Vec::new();
    for i in 1..bin_powers.len() {
        let prev = bin_powers[i - 1].2;
        let curr = bin_powers[i].2;
        let next = if i + 1 < bin_powers.len() {
            bin_powers[i + 1].2
        } else if series.is_complex {
            bin_powers[0].2
        } else {
            0.0
        };
        if curr >= prev && curr >= next && curr > 0.0 {
            peaks.push(FftPeak {
                bin: bin_powers[i].0,
                freq_hz: bin_powers[i].1,
                power_dbfs: to_db(curr.sqrt()),
            });
        }
    }
    peaks.sort_by(|a, b| b.power_dbfs.total_cmp(&a.power_dbfs));
    peaks.truncate(top_k);

    Ok(FftReport {
        nfft: n,
        is_complex: series.is_complex,
        sample_rate_hz,
        bin_resolution_hz: bin_res,
        dc_power_dbfs,
        fundamental,
        sfdr_db,
        sinad_db,
        top_peaks: peaks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CaptureFormat;
    use proptest::prelude::*;

    #[test]
    fn fft_detects_exact_tone_frequency_and_high_sfdr() {
        let fs = 1024.0;
        let n = 1024;
        let f0 = 100.0; // exact bin 100
        let samples: Vec<Complex> = (0..n)
            .map(|i| Complex::real((2.0 * PI * f0 * (i as f64) / fs).cos()))
            .collect();
        let series = SampleSeries {
            samples,
            is_complex: false,
            format: CaptureFormat::F32,
            source_dtype: "<f4".into(),
        };
        let report = fft_peaks(&series, fs, Some(1024), 5).unwrap();
        let fund = report.fundamental.unwrap();
        assert_eq!(fund.bin, 100);
        assert!((fund.freq_hz - 100.0).abs() < 1e-6);
        assert!(
            fund.power_dbfs.abs() < 0.05,
            "expected ~0 dBFS, got {}",
            fund.power_dbfs
        );
        assert!(report.sfdr_db.unwrap() > 80.0);
    }

    #[test]
    fn compare_golden_recovers_exact_lag_and_flags_violation() {
        let golden: Vec<Complex> = (0..128)
            .map(|i| Complex::real((i as f64 * 0.31).sin() + 0.5 * (i as f64 * 0.77).cos()))
            .collect();
        let mut candidate = vec![Complex::ZERO; 5];
        candidate.extend_from_slice(&golden);
        candidate[25].re += 0.25; // violation at golden index 20, candidate index 25

        let report = compare_golden(&golden, &candidate, 16, 1e-3).unwrap();
        assert_eq!(report.best_lag, 5);
        assert_eq!(report.exceeds_tol_count, 1);
        let v = report.first_violation.unwrap();
        assert_eq!(v.golden_index, 20);
        assert_eq!(v.candidate_index, 25);
        assert!((v.abs_err - 0.25).abs() < 1e-9);
    }

    proptest! {
        #[test]
        fn parseval_theorem_holds_for_radix2_fft(
            re in proptest::collection::vec(-10.0_f64..10.0_f64, 64),
            im in proptest::collection::vec(-10.0_f64..10.0_f64, 64),
        ) {
            let mut buf: Vec<Complex> = re.into_iter().zip(im).map(|(r, i)| Complex::new(r, i)).collect();
            let time_energy: f64 = buf.iter().map(|c| c.norm_sq()).sum();
            fft_in_place(&mut buf).unwrap();
            let freq_energy: f64 = buf.iter().map(|c| c.norm_sq()).sum::<f64>() / (buf.len() as f64);
            prop_assert!((time_energy - freq_energy).abs() < 1e-7 * time_energy.max(1.0));
        }
    }
}
