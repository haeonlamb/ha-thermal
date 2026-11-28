//! Statistics utilities: quantiles, normal distribution helpers (numerically stable for
//! interval-censored likelihoods), OLS with classical and bootstrap confidence intervals,
//! Kaplan-Meier for right-censored durations, autocorrelation and Ljung-Box.

use crate::linalg::Mat;
use crate::rng::Rng;
use serde::{Deserialize, Serialize};

pub const SQRT_2: f64 = std::f64::consts::SQRT_2;
pub const INV_SQRT_2PI: f64 = 0.398_942_280_401_432_7;
pub const LN_SQRT_2PI: f64 = 0.918_938_533_204_672_8;

pub fn finite(v: &[f64]) -> Vec<f64> {
    v.iter().copied().filter(|x| x.is_finite()).collect()
}

pub fn mean(v: &[f64]) -> f64 {
    let f: Vec<f64> = finite(v);
    if f.is_empty() {
        return f64::NAN;
    }
    f.iter().sum::<f64>() / f.len() as f64
}

pub fn variance(v: &[f64]) -> f64 {
    let f = finite(v);
    if f.len() < 2 {
        return f64::NAN;
    }
    let m = f.iter().sum::<f64>() / f.len() as f64;
    f.iter().map(|x| (x - m) * (x - m)).sum::<f64>() / (f.len() - 1) as f64
}

pub fn sd(v: &[f64]) -> f64 {
    variance(v).sqrt()
}

pub fn rmse(v: &[f64]) -> f64 {
    let f = finite(v);
    if f.is_empty() {
        return f64::NAN;
    }
    (f.iter().map(|x| x * x).sum::<f64>() / f.len() as f64).sqrt()
}

/// Linear-interpolated quantile (type 7) of the finite values.
pub fn quantile(v: &[f64], p: f64) -> f64 {
    let mut f = finite(v);
    if f.is_empty() {
        return f64::NAN;
    }
    f.sort_by(|a, b| a.partial_cmp(b).unwrap());
    quantile_sorted(&f, p)
}

pub fn quantile_sorted(f: &[f64], p: f64) -> f64 {
    if f.is_empty() {
        return f64::NAN;
    }
    let h = (f.len() - 1) as f64 * p.clamp(0.0, 1.0);
    let lo = h.floor() as usize;
    let hi = (lo + 1).min(f.len() - 1);
    f[lo] + (h - lo as f64) * (f[hi] - f[lo])
}

pub fn median(v: &[f64]) -> f64 {
    quantile(v, 0.5)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Summary {
    pub n: usize,
    pub mean: f64,
    pub median: f64,
    pub p20: f64,
    pub p80: f64,
    pub min: f64,
    pub max: f64,
    /// Bootstrap 95% CI of the median.
    pub median_ci: [f64; 2],
}

pub fn summarize(v: &[f64], seed: u64) -> Summary {
    let f = finite(v);
    if f.is_empty() {
        return Summary { n: 0, mean: f64::NAN, median: f64::NAN, p20: f64::NAN, p80: f64::NAN, min: f64::NAN, max: f64::NAN, median_ci: [f64::NAN, f64::NAN] };
    }
    let mut s = f.clone();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let ci = bootstrap_ci(&f, median, 2000, seed);
    Summary {
        n: f.len(),
        mean: f.iter().sum::<f64>() / f.len() as f64,
        median: quantile_sorted(&s, 0.5),
        p20: quantile_sorted(&s, 0.2),
        p80: quantile_sorted(&s, 0.8),
        min: s[0],
        max: s[s.len() - 1],
        median_ci: ci,
    }
}

/// Percentile bootstrap CI (95%) of a statistic of a sample.
pub fn bootstrap_ci<F: Fn(&[f64]) -> f64>(v: &[f64], stat: F, b: usize, seed: u64) -> [f64; 2] {
    if v.len() < 2 {
        return [f64::NAN, f64::NAN];
    }
    let mut rng = Rng::new(seed);
    let mut out = Vec::with_capacity(b);
    let mut buf = vec![0.0; v.len()];
    for _ in 0..b {
        for x in buf.iter_mut() {
            *x = v[rng.below(v.len())];
        }
        let s = stat(&buf);
        if s.is_finite() {
            out.push(s);
        }
    }
    [quantile(&out, 0.025), quantile(&out, 0.975)]
}

// ---------------------------------------------------------------------------
// Normal distribution
// ---------------------------------------------------------------------------

pub fn norm_pdf(x: f64) -> f64 {
    INV_SQRT_2PI * (-0.5 * x * x).exp()
}

/// Complementary error function (W. J. Cody style rational approximations via erfcx).
pub fn erfc(x: f64) -> f64 {
    if x < 0.0 { 2.0 - erfc(-x) } else { erfcx(x) * (-x * x).exp() }
}

/// Scaled complementary error function erfcx(x) = exp(x^2) erfc(x), for x >= 0 accurate
/// to ~1e-13; for x < 0 uses the reflection.
pub fn erfcx(x: f64) -> f64 {
    if x < 0.0 {
        return 2.0 * (x * x).exp() - erfcx(-x);
    }
    if x < 2.0 {
        // erfc via erf Taylor series, then scale.
        let erf = erf_series(x);
        return (x * x).exp() * (1.0 - erf);
    }
    if x < 26.0 {
        // Continued fraction (Lentz) for erfc(x) * exp(x^2) * sqrt(pi)
        // erfc(x) = exp(-x^2)/sqrt(pi) * 1/(x + 1/2/(x + 1/(x + 3/2/(x + ...))))
        let mut f;
        let tiny = 1e-300;
        let mut c;
        let mut d;
        // b0 = x, a_n = n/2
        f = x;
        if f == 0.0 {
            f = tiny;
        }
        c = f;
        d = 0.0;
        for n in 1..300 {
            let an = n as f64 * 0.5;
            let bn = x;
            d = bn + an * d;
            if d.abs() < tiny {
                d = tiny;
            }
            c = bn + an / c;
            if c.abs() < tiny {
                c = tiny;
            }
            d = 1.0 / d;
            let delta = c * d;
            f *= delta;
            if (delta - 1.0).abs() < 1e-15 {
                break;
            }
        }
        return 1.0 / (f * std::f64::consts::PI.sqrt());
    }
    // Asymptotic expansion
    let x2 = x * x;
    let s = 1.0 - 0.5 / x2 + 0.75 / (x2 * x2) - 1.875 / (x2 * x2 * x2);
    s / (x * std::f64::consts::PI.sqrt())
}

fn erf_series(x: f64) -> f64 {
    // erf(x) = 2/sqrt(pi) * sum_{n} (-1)^n x^(2n+1) / (n! (2n+1))
    let mut sum = 0.0;
    let mut term = x;
    let x2 = x * x;
    for n in 0..60 {
        let t = term / (2 * n + 1) as f64;
        sum += t;
        if t.abs() < 1e-17 * sum.abs() {
            break;
        }
        term *= -x2 / (n + 1) as f64;
    }
    2.0 / std::f64::consts::PI.sqrt() * sum
}

pub fn norm_cdf(x: f64) -> f64 {
    0.5 * erfc(-x / SQRT_2)
}

/// ln Phi(x), stable in both tails.
pub fn ln_norm_cdf(x: f64) -> f64 {
    if x > 0.0 {
        let q = 0.5 * erfc(x / SQRT_2);
        (-q).ln_1p()
    } else {
        // Phi(x) = 0.5 erfcx(-x/sqrt2) exp(-x^2/2)
        (0.5 * erfcx(-x / SQRT_2)).ln() - 0.5 * x * x
    }
}

/// Inverse of the standard normal CDF (Acklam + one Halley refinement step).
pub fn norm_ppf(p: f64) -> f64 {
    if p <= 0.0 {
        return f64::NEG_INFINITY;
    }
    if p >= 1.0 {
        return f64::INFINITY;
    }
    let a =
        [-3.969_683_028_665_376e1, 2.209_460_984_245_205e2, -2.759_285_104_469_687e2, 1.383_577_518_672_69e2, -3.066_479_806_614_716e1, 2.506_628_277_459_239];
    let b = [-5.447_609_879_822_406e1, 1.615_858_368_580_409e2, -1.556_989_798_598_866e2, 6.680_131_188_771_972e1, -1.328_068_155_288_572e1];
    let c =
        [-7.784_894_002_430_293e-3, -3.223_964_580_411_365e-1, -2.400_758_277_161_838, -2.549_732_539_343_734, 4.374_664_141_464_968, 2.938_163_982_698_783];
    let d = [7.784_695_709_041_462e-3, 3.224_671_290_700_398e-1, 2.445_134_137_142_996, 3.754_408_661_907_416];
    let plow = 0.02425;
    let x = if p < plow {
        let q = (-2.0 * p.ln()).sqrt();
        (((((c[0] * q + c[1]) * q + c[2]) * q + c[3]) * q + c[4]) * q + c[5]) / ((((d[0] * q + d[1]) * q + d[2]) * q + d[3]) * q + 1.0)
    } else if p <= 1.0 - plow {
        let q = p - 0.5;
        let r = q * q;
        (((((a[0] * r + a[1]) * r + a[2]) * r + a[3]) * r + a[4]) * r + a[5]) * q / (((((b[0] * r + b[1]) * r + b[2]) * r + b[3]) * r + b[4]) * r + 1.0)
    } else {
        let q = (-2.0 * (1.0 - p).ln()).sqrt();
        -(((((c[0] * q + c[1]) * q + c[2]) * q + c[3]) * q + c[4]) * q + c[5]) / ((((d[0] * q + d[1]) * q + d[2]) * q + d[3]) * q + 1.0)
    };
    // Halley refinement
    let e = norm_cdf(x) - p;
    let u = e * (2.0 * std::f64::consts::PI).sqrt() * (x * x / 2.0).exp();
    x - u / (1.0 + x * u / 2.0)
}

/// Probability mass and first two moments of a standard normal truncated to [a, b).
/// Returns (ln Z, E[z | a<=z<b], Var[z | a<=z<b]). Stable for intervals deep in a tail.
pub fn truncated_std_normal(a: f64, b: f64) -> (f64, f64, f64) {
    debug_assert!(b > a);
    // Work on the side where the interval lies further in the tail by mirroring.
    if a > 0.0 {
        // Both in upper tail region (a>0): use mirrored lower-tail formulas.
        let (lz, m, v) = truncated_std_normal(-b, -a);
        return (lz, -m, v);
    }
    if b > 0.0 {
        // Interval straddles zero: direct computation is stable.
        let z = norm_cdf(b) - norm_cdf(a);
        let z = z.max(1e-300);
        let pa = if a.is_finite() { norm_pdf(a) } else { 0.0 };
        let pb = if b.is_finite() { norm_pdf(b) } else { 0.0 };
        let apa = if a.is_finite() { a * pa } else { 0.0 };
        let bpb = if b.is_finite() { b * pb } else { 0.0 };
        let m = (pa - pb) / z;
        let v = 1.0 + (apa - bpb) / z - m * m;
        return (z.ln(), m, v.max(1e-12));
    }
    // a < b <= 0: lower tail. Use s = -a >= -b = t >= 0. Phi(a) = 0.5 erfcx(s/sqrt2) e^{-s^2/2}.
    let s = -a;
    let t = -b;
    // Z = Phi(b) - Phi(a) = 0.5 e^{-t^2/2} [erfcx(t/√2) - erfcx(s/√2) e^{-(s^2-t^2)/2}]
    let ex = if s.is_finite() { (-(s * s - t * t) / 2.0).exp() } else { 0.0 };
    let gt = erfcx(t / SQRT_2);
    let gs = if s.is_finite() { erfcx(s / SQRT_2) } else { 0.0 };
    let bracket = (gt - gs * ex).max(1e-300);
    let lnz = (0.5 * bracket).ln() - 0.5 * t * t;
    // phi(a) - phi(b) = INV_SQRT_2PI e^{-t^2/2} (ex - 1)
    let m = INV_SQRT_2PI * (ex - 1.0) / (0.5 * bracket);
    // a phi(a) - b phi(b) = INV_SQRT_2PI e^{-t^2/2} ( -s ex + t )
    let sex = if s.is_finite() { s * ex } else { 0.0 };
    let num2 = INV_SQRT_2PI * (t - sex) / (0.5 * bracket);
    let v = 1.0 + num2 - m * m;
    (lnz, m, v.max(1e-12))
}

// ---------------------------------------------------------------------------
// Gamma functions (for chi-square p-values)
// ---------------------------------------------------------------------------

pub fn ln_gamma(x: f64) -> f64 {
    // Lanczos approximation (g=7, n=9)
    let g = 7.0;
    let coef = [
        0.999_999_999_999_809_9,
        676.520_368_121_885_1,
        -1_259.139_216_722_402_8,
        771.323_428_777_653_1,
        -176.615_029_162_140_6,
        12.507_343_278_686_905,
        -0.138_571_095_265_720_12,
        9.984_369_578_019_572e-6,
        1.505_632_735_149_311_6e-7,
    ];
    if x < 0.5 {
        let pi = std::f64::consts::PI;
        return (pi / (pi * x).sin()).ln() - ln_gamma(1.0 - x);
    }
    let x = x - 1.0;
    let mut a = coef[0];
    let t = x + g + 0.5;
    for (i, c) in coef.iter().enumerate().skip(1) {
        a += c / (x + i as f64);
    }
    0.5 * (2.0 * std::f64::consts::PI).ln() + (x + 0.5) * t.ln() - t + a.ln()
}

/// Regularized upper incomplete gamma Q(a, x).
pub fn gamma_q(a: f64, x: f64) -> f64 {
    if x <= 0.0 {
        return 1.0;
    }
    if x < a + 1.0 {
        // series for P
        let mut sum = 1.0 / a;
        let mut del = sum;
        let mut ap = a;
        for _ in 0..1000 {
            ap += 1.0;
            del *= x / ap;
            sum += del;
            if del.abs() < sum.abs() * 1e-15 {
                break;
            }
        }
        let p = sum * (-x + a * x.ln() - ln_gamma(a)).exp();
        (1.0 - p).clamp(0.0, 1.0)
    } else {
        // continued fraction for Q
        let tiny = 1e-300;
        let mut b = x + 1.0 - a;
        let mut c = 1.0 / tiny;
        let mut d = 1.0 / b;
        let mut h = d;
        for i in 1..1000 {
            let an = -(i as f64) * (i as f64 - a);
            b += 2.0;
            d = an * d + b;
            if d.abs() < tiny {
                d = tiny;
            }
            c = b + an / c;
            if c.abs() < tiny {
                c = tiny;
            }
            d = 1.0 / d;
            let del = d * c;
            h *= del;
            if (del - 1.0).abs() < 1e-15 {
                break;
            }
        }
        (h * (-x + a * x.ln() - ln_gamma(a)).exp()).clamp(0.0, 1.0)
    }
}

pub fn chi2_sf(x: f64, dof: f64) -> f64 {
    gamma_q(dof / 2.0, x / 2.0)
}

// ---------------------------------------------------------------------------
// Time-series diagnostics
// ---------------------------------------------------------------------------

/// Sample autocorrelation of the finite values (gaps are skipped pairwise).
pub fn acf(x: &[f64], max_lag: usize) -> Vec<f64> {
    let m = mean(x);
    let mut den = 0.0;
    let mut cnt0 = 0usize;
    for v in x.iter().filter(|v| v.is_finite()) {
        den += (v - m) * (v - m);
        cnt0 += 1;
    }
    if cnt0 < 3 || den <= 0.0 {
        return vec![f64::NAN; max_lag + 1];
    }
    let den = den / cnt0 as f64;
    let mut out = vec![1.0];
    for k in 1..=max_lag {
        let mut s = 0.0;
        let mut c = 0usize;
        for i in k..x.len() {
            if x[i].is_finite() && x[i - k].is_finite() {
                s += (x[i] - m) * (x[i - k] - m);
                c += 1;
            }
        }
        out.push(if c > 0 { s / c as f64 / den } else { f64::NAN });
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LjungBox {
    pub lags: usize,
    pub q: f64,
    pub p_value: f64,
    pub n: usize,
    pub acf1: f64,
}

pub fn ljung_box(x: &[f64], lags: usize, fitted_params: usize) -> LjungBox {
    let n = x.iter().filter(|v| v.is_finite()).count();
    let r = acf(x, lags);
    let mut q = 0.0;
    for (k, rk) in r.iter().enumerate().skip(1) {
        if rk.is_finite() {
            q += rk * rk / (n as f64 - k as f64);
        }
    }
    q *= n as f64 * (n as f64 + 2.0);
    let dof = (lags.saturating_sub(fitted_params)).max(1) as f64;
    LjungBox { lags, q, p_value: chi2_sf(q, dof), n, acf1: r.get(1).copied().unwrap_or(f64::NAN) }
}

// ---------------------------------------------------------------------------
// Regression
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OlsResult {
    pub names: Vec<String>,
    pub beta: Vec<f64>,
    pub se: Vec<f64>,
    /// Bootstrap 95% percentile CI per coefficient.
    pub ci95: Vec<[f64; 2]>,
    pub r2: f64,
    pub r2_ci95: [f64; 2],
    pub adj_r2: f64,
    pub resid_sd: f64,
    pub n: usize,
}

/// Fit y = X beta (X must contain an intercept column if wanted). Returns beta, se, r2.
pub fn ols_fit(x: &[Vec<f64>], y: &[f64]) -> Option<(Vec<f64>, Vec<f64>, f64, f64)> {
    let n = y.len();
    if n == 0 {
        return None;
    }
    let p = x[0].len();
    if n <= p {
        return None;
    }
    let mut xtx = Mat::zeros(p, p);
    let mut xty = vec![0.0; p];
    for (row, &yi) in x.iter().zip(y) {
        for a in 0..p {
            xty[a] += row[a] * yi;
            for b in 0..p {
                xtx[(a, b)] += row[a] * row[b];
            }
        }
    }
    for a in 0..p {
        xtx[(a, a)] += 1e-10 * (1.0 + xtx[(a, a)]);
    }
    let inv = xtx.inverse()?;
    let beta: Vec<f64> = (0..p).map(|a| (0..p).map(|b| inv[(a, b)] * xty[b]).sum()).collect();
    let ym = y.iter().sum::<f64>() / n as f64;
    let mut sse = 0.0;
    let mut sst = 0.0;
    for (row, &yi) in x.iter().zip(y) {
        let yh: f64 = row.iter().zip(&beta).map(|(a, b)| a * b).sum();
        sse += (yi - yh) * (yi - yh);
        sst += (yi - ym) * (yi - ym);
    }
    let s2 = sse / (n - p) as f64;
    let se = (0..p).map(|a| (inv[(a, a)] * s2).max(0.0).sqrt()).collect();
    let r2 = if sst > 0.0 { 1.0 - sse / sst } else { f64::NAN };
    Some((beta, se, r2, s2.sqrt()))
}

/// OLS with an automatic intercept and case-resampling bootstrap CIs.
pub fn ols(names: &[&str], cols: &[Vec<f64>], y: &[f64], boot: usize, seed: u64) -> Option<OlsResult> {
    // assemble complete cases
    let n0 = y.len();
    let mut rows = Vec::new();
    let mut ys = Vec::new();
    'outer: for i in 0..n0 {
        if !y[i].is_finite() {
            continue;
        }
        let mut r = vec![1.0];
        for c in cols {
            if !c[i].is_finite() {
                continue 'outer;
            }
            r.push(c[i]);
        }
        rows.push(r);
        ys.push(y[i]);
    }
    let n = ys.len();
    let p = cols.len() + 1;
    let (beta, se, r2, rsd) = ols_fit(&rows, &ys)?;
    let mut rng = Rng::new(seed);
    let mut bs: Vec<Vec<f64>> = vec![Vec::new(); p];
    let mut r2s = Vec::new();
    let mut xr = Vec::with_capacity(n);
    let mut yr = Vec::with_capacity(n);
    for _ in 0..boot {
        xr.clear();
        yr.clear();
        for _ in 0..n {
            let k = rng.below(n);
            xr.push(rows[k].clone());
            yr.push(ys[k]);
        }
        if let Some((b, _, r2b, _)) = ols_fit(&xr, &yr) {
            for j in 0..p {
                bs[j].push(b[j]);
            }
            if r2b.is_finite() {
                r2s.push(r2b);
            }
        }
    }
    let ci95 = bs.iter().map(|v| [quantile(v, 0.025), quantile(v, 0.975)]).collect();
    let mut nm = vec!["intercept".to_string()];
    nm.extend(names.iter().map(|s| s.to_string()));
    let adj = if n > p { 1.0 - (1.0 - r2) * (n as f64 - 1.0) / (n as f64 - p as f64) } else { f64::NAN };
    Some(OlsResult { names: nm, beta, se, ci95, r2, r2_ci95: [quantile(&r2s, 0.025), quantile(&r2s, 0.975)], adj_r2: adj, resid_sd: rsd, n })
}

// ---------------------------------------------------------------------------
// Kaplan-Meier
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct KmSummary {
    pub n: usize,
    pub n_events: usize,
    pub median: f64,
    pub p20: f64,
    pub p80: f64,
    pub median_ci: [f64; 2],
}

/// Quantile of the time-to-event distribution from a Kaplan-Meier estimate.
/// `obs` = (duration, event_observed). Returns NaN if the survival never drops to 1-p.
pub fn km_quantile(obs: &[(f64, bool)], p: f64) -> f64 {
    let mut v: Vec<(f64, bool)> = obs.iter().copied().filter(|o| o.0.is_finite()).collect();
    v.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap().then(b.1.cmp(&a.1)));
    let mut at_risk = v.len() as f64;
    let mut s = 1.0;
    let mut i = 0;
    while i < v.len() {
        let t = v[i].0;
        let mut d = 0.0;
        let mut c = 0.0;
        while i < v.len() && v[i].0 == t {
            if v[i].1 {
                d += 1.0;
            } else {
                c += 1.0;
            }
            i += 1;
        }
        if d > 0.0 && at_risk > 0.0 {
            s *= 1.0 - d / at_risk;
            if s <= 1.0 - p + 1e-12 {
                return t;
            }
        }
        at_risk -= d + c;
    }
    f64::NAN
}

pub fn km_summary(obs: &[(f64, bool)], seed: u64) -> KmSummary {
    let n = obs.len();
    let ne = obs.iter().filter(|o| o.1).count();
    let mut rng = Rng::new(seed);
    let mut meds = Vec::new();
    if n >= 3 {
        let mut buf = Vec::with_capacity(n);
        for _ in 0..1000 {
            buf.clear();
            for _ in 0..n {
                buf.push(obs[rng.below(n)]);
            }
            let m = km_quantile(&buf, 0.5);
            if m.is_finite() {
                meds.push(m);
            }
        }
    }
    KmSummary {
        n,
        n_events: ne,
        median: km_quantile(obs, 0.5),
        p20: km_quantile(obs, 0.2),
        p80: km_quantile(obs, 0.8),
        median_ci: [quantile(&meds, 0.025), quantile(&meds, 0.975)],
    }
}

/// Simple least squares line y = a + b x over finite pairs. Returns (a, b, r2, n).
pub fn linfit(x: &[f64], y: &[f64]) -> (f64, f64, f64, usize) {
    let pairs: Vec<(f64, f64)> = x.iter().zip(y).filter(|(a, b)| a.is_finite() && b.is_finite()).map(|(a, b)| (*a, *b)).collect();
    let n = pairs.len();
    if n < 2 {
        return (f64::NAN, f64::NAN, f64::NAN, n);
    }
    let mx = pairs.iter().map(|p| p.0).sum::<f64>() / n as f64;
    let my = pairs.iter().map(|p| p.1).sum::<f64>() / n as f64;
    let sxx: f64 = pairs.iter().map(|p| (p.0 - mx).powi(2)).sum();
    let sxy: f64 = pairs.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum();
    let syy: f64 = pairs.iter().map(|p| (p.1 - my).powi(2)).sum();
    if sxx <= 0.0 {
        return (my, f64::NAN, f64::NAN, n);
    }
    let b = sxy / sxx;
    let a = my - b * mx;
    let r2 = if syy > 0.0 { sxy * sxy / (sxx * syy) } else { f64::NAN };
    (a, b, r2, n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_functions() {
        assert!((norm_cdf(0.0) - 0.5).abs() < 1e-15);
        assert!((norm_cdf(1.959_963_984_540_054) - 0.975).abs() < 1e-12);
        assert!((norm_cdf(-3.0) - 0.001_349_898_031_630_094_6).abs() < 1e-14);
        assert!((norm_ppf(0.975) - 1.959_963_984_540_054).abs() < 1e-9);
        assert!((ln_norm_cdf(-40.0) - (-804.608_442_013_754)).abs() < 1e-3);
        for x in [0.1, 0.7, 2.0, 5.0, 10.0] {
            let e = erfc(x);
            assert!(e > 0.0);
        }
        assert!((erfc(0.5) - 0.479_500_122_186_953_5).abs() < 1e-13);
        assert!((erfc(2.0) - 0.004_677_734_981_047_266).abs() < 1e-15);
        assert!((erfc(3.0) - 2.209_049_699_858_544e-5).abs() < 1e-17);
    }

    #[test]
    fn truncated_moments_match_numeric() {
        for &(a, b) in &[(-0.5, 0.5), (-3.0, -2.0), (2.0, 3.0), (-12.0, -11.0), (8.0, 9.5), (-1.0, 4.0)] {
            // numeric integration
            let nsteps = 200_000;
            let h = (b - a) / nsteps as f64;
            let (mut z, mut m1, mut m2) = (0.0, 0.0, 0.0);
            for i in 0..nsteps {
                let x = a + (i as f64 + 0.5) * h;
                let p = norm_pdf(x) * h;
                z += p;
                m1 += x * p;
                m2 += x * x * p;
            }
            let (lz, m, v) = truncated_std_normal(a, b);
            if z > 1e-250 {
                let mm = m1 / z;
                let vv = m2 / z - mm * mm;
                assert!((lz - z.ln()).abs() < 1e-4 * (1.0 + z.ln().abs()), "{a} {b}");
                assert!((m - mm).abs() < 1e-4, "{a} {b} {m} {mm}");
                assert!((v - vv).abs() < 1e-3, "{a} {b} {v} {vv}");
            }
        }
    }

    #[test]
    fn gamma_and_chi2() {
        assert!((ln_gamma(5.0) - 24f64.ln()).abs() < 1e-12);
        // chi2 sf(3.84, 1) ~ 0.05
        assert!((chi2_sf(3.841_458_820_694_124, 1.0) - 0.05).abs() < 1e-6);
        assert!((chi2_sf(18.307_038_053_275_146, 10.0) - 0.05).abs() < 1e-6);
    }

    #[test]
    fn ols_recovers_line() {
        let x: Vec<f64> = (0..50).map(|i| i as f64).collect();
        let y: Vec<f64> = x.iter().map(|v| 2.0 + 0.5 * v).collect();
        let r = ols(&["x"], &[x], &y, 50, 1).unwrap();
        assert!((r.beta[0] - 2.0).abs() < 1e-8);
        assert!((r.beta[1] - 0.5).abs() < 1e-8);
        assert!(r.r2 > 0.999_999);
    }

    #[test]
    fn km_basic() {
        let obs = vec![(1.0, true), (2.0, true), (3.0, false), (4.0, true), (5.0, true)];
        let m = km_quantile(&obs, 0.5);
        assert_eq!(m, 4.0);
        assert!((quantile(&[1.0, 2.0, 3.0, 4.0], 0.5) - 2.5).abs() < 1e-12);
    }
}
