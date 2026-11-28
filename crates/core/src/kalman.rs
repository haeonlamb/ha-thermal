//! Continuous-discrete Kalman filter with exact (matrix-exponential) discretisation and three
//! measurement channels:
//!  * fine 0.1 C ceiling sensor: y = Ta + b(t) + e, where the offset b(t) is an Ornstein-Uhlenbeck
//!    process around b_fine with time constant tau_b (stratification / local air movement around the
//!    ceiling cassette intake vs. the wall thermostat);
//!    Gaussian with a small outlier mixture;
//!  * auxiliary sensor (Awair):  y = Ta + b_aux + e;
//!  * heater thermostat: integer k observed iff Ta + e in [k-0.5, k+0.5)  (interval-censored).
//!
//! The censored update is an assumed-density (moment-matched) update: the exact likelihood
//! P(k-0.5 <= Ta+e < k+0.5) under the Gaussian predictive and the exact truncated-normal
//! posterior moments, projected back to a Gaussian. This is the "better than 1/12 C^2" option.
//!
//! Filter state: z = [Ta, Tf, b] (Tf unused for 1R1C, b unused without a fine sensor).

use crate::model::{Channels, DiscCache, Input, P, Params};
use crate::stats::{LN_SQRT_2PI, norm_cdf, norm_ppf, truncated_std_normal};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Use {
    /// update the state and add to the log-likelihood
    Fit,
    /// update the state, no likelihood (evaluation context)
    Update,
    /// prediction only (held-out data)
    Skip,
}

#[derive(Debug, Clone, Copy)]
pub struct Step {
    pub inp: Input,
    pub y_fine: f64,
    pub y_h: f64,
    pub y_aux: f64,
    /// extra process variance (C^2/h) e.g. while the aircon runs (unmodelled cooling)
    pub extra_q: f64,
}

#[derive(Debug, Clone)]
pub struct FitData {
    pub room: String,
    pub dt_h: f64,
    pub t: Vec<i64>,
    pub steps: Vec<Step>,
    pub ch: Channels,
}

#[derive(Debug, Clone, Default)]
pub struct FilterOut {
    pub loglik: f64,
    pub n_obs: usize,
    /// standardised innovations of the fine channel (NaN where absent)
    pub innov_fine: Vec<f64>,
    /// mid-p normal-quantile residuals of the heater channel
    pub resid_h: Vec<f64>,
    /// filtered state means [Ta, Tf, b]
    pub x: Vec<[f64; 3]>,
    pub var_ta: Vec<f64>,
}

const EPS_OUT: f64 = 0.003;
const SIG_OUT: f64 = 2.0;
const NS: usize = 3;
type V3 = [f64; NS];
type M3 = [[f64; NS]; NS];

pub fn initial_state(p: &Params, d: &FitData) -> (V3, M3) {
    let mut ta = f64::NAN;
    for s in d.steps.iter().take(24) {
        if s.y_h.is_finite() {
            ta = s.y_h;
            break;
        }
        if s.y_fine.is_finite() {
            ta = s.y_fine - p.get(P::BFine);
            break;
        }
    }
    if !ta.is_finite() {
        ta = 21.0;
    }
    let mut pm = [[0.0; NS]; NS];
    pm[0][0] = 1.0;
    pm[1][1] = 16.0;
    pm[2][2] = 0.25;
    ([ta, ta + 1.0, p.get(P::BFine)], pm)
}

/// Scalar linear-Gaussian update with H selecting `idx` components (sum), outlier mixture.
/// Returns (log-likelihood contribution, standardised innovation).
#[inline]
fn gauss_update(m: &mut V3, pm: &mut M3, h: &[f64; NS], y: f64, r: f64) -> (f64, f64) {
    let mut hm = 0.0;
    let mut ph = [0.0; NS];
    for i in 0..NS {
        hm += h[i] * m[i];
        for j in 0..NS {
            ph[i] += pm[i][j] * h[j];
        }
    }
    let mut sv = r;
    for i in 0..NS {
        sv += h[i] * ph[i];
    }
    let nu = y - hm;
    let l_in = (1.0 - EPS_OUT) * (-0.5 * nu * nu / sv).exp() / sv.sqrt();
    let so = sv + SIG_OUT * SIG_OUT;
    let l_out = EPS_OUT * (-0.5 * nu * nu / so).exp() / so.sqrt();
    let lt = (l_in + l_out).max(1e-300);
    let w = l_in / lt;
    let mut m_up = *m;
    let mut p_up = *pm;
    for i in 0..NS {
        let k = ph[i] / sv;
        m_up[i] += k * nu;
        for j in 0..NS {
            p_up[i][j] -= k * ph[j];
        }
    }
    mix(m, pm, &m_up, &p_up, w);
    (lt.ln() - LN_SQRT_2PI, nu / sv.sqrt())
}

/// Run the filter. `mask[k]` controls how the observations of step k are used.
pub fn filter(p: &Params, d: &FitData, cache: &mut DiscCache, mask: Option<&[Use]>, store: bool) -> FilterOut {
    let n = p.n();
    let (mut m, mut pm) = initial_state(p, d);
    let mut out = FilterOut::default();
    if store {
        out.innov_fine = vec![f64::NAN; d.steps.len()];
        out.resid_h = vec![f64::NAN; d.steps.len()];
        out.x = Vec::with_capacity(d.steps.len());
        out.var_ta = Vec::with_capacity(d.steps.len());
    }
    let s2_fine = p.get(P::SigFine).powi(2);
    let s2_h = p.get(P::SigH).powi(2);
    let b_aux = p.get(P::BAux);
    let s2_aux = p.get(P::SigAux).powi(2);
    let tau_b = p.get(P::TauB).max(1e-3);
    let fb = (-d.dt_h / tau_b).exp();
    let qb = if d.ch.fine { p.get(P::SigB).powi(2) * tau_b / 2.0 * (1.0 - fb * fb) } else { 0.0 };
    let b_mean = p.get(P::BFine);
    let h_fine = [1.0, 0.0, 1.0];
    let h_ta = [1.0, 0.0, 0.0];
    let mut ll = 0.0;
    let mut nobs = 0usize;
    for (k, s) in d.steps.iter().enumerate() {
        // ---- predict (thermal block 0..n, offset block 2)
        let disc = cache.get(p, s.inp.wind);
        let f = p.forcing(&s.inp);
        let mut mn = m;
        if d.ch.fine {
            mn[2] = b_mean + fb * (m[2] - b_mean);
        }
        for i in 0..n {
            let mut acc = 0.0;
            for j in 0..n {
                acc += disc.phi[i][j] * m[j] + disc.psi[i][j] * f[j];
            }
            mn[i] = acc;
        }
        // F = blockdiag(Phi, 1) acting on indices (0..n) and 2
        let mut fp = [[0.0; NS]; NS]; // F P
        for i in 0..NS {
            for j in 0..NS {
                fp[i][j] = if i < n {
                    (0..n).map(|a| disc.phi[i][a] * pm[a][j]).sum()
                } else if i == 2 && d.ch.fine {
                    fb * pm[i][j]
                } else {
                    pm[i][j]
                };
            }
        }
        let mut pn = [[0.0; NS]; NS];
        for i in 0..NS {
            for j in 0..NS {
                pn[i][j] = if j < n {
                    (0..n).map(|b| fp[i][b] * disc.phi[j][b]).sum()
                } else if j == 2 && d.ch.fine {
                    fb * fp[i][j]
                } else {
                    fp[i][j]
                };
            }
        }
        for i in 0..n {
            for j in 0..n {
                pn[i][j] += disc.q[i][j];
            }
        }
        pn[2][2] += qb;
        if s.extra_q > 0.0 {
            pn[0][0] += s.extra_q * d.dt_h;
        }
        m = mn;
        pm = pn;
        let usage = mask.map(|mk| mk[k]).unwrap_or(Use::Fit);
        if usage != Use::Skip {
            if d.ch.fine && s.y_fine.is_finite() && s.extra_q == 0.0 {
                let (l, z) = gauss_update(&mut m, &mut pm, &h_fine, s.y_fine, s2_fine);
                if usage == Use::Fit {
                    ll += l;
                    nobs += 1;
                }
                if store {
                    out.innov_fine[k] = z;
                }
            }
            if d.ch.aux && s.y_aux.is_finite() && s.extra_q == 0.0 {
                let (l, _) = gauss_update(&mut m, &mut pm, &h_ta, s.y_aux - b_aux, s2_aux);
                if usage == Use::Fit {
                    ll += l;
                    nobs += 1;
                }
            }
            if s.y_h.is_finite() {
                let mu = m[0];
                let sv = pm[0][0] + s2_h;
                let sd = sv.sqrt();
                let a = (s.y_h - 0.5 - mu) / sd;
                let b = (s.y_h + 0.5 - mu) / sd;
                let (lnz, mt, vt) = truncated_std_normal(a, b);
                let z = lnz.exp();
                let p_in = (1.0 - EPS_OUT) * z;
                let p_out = EPS_OUT / 15.0;
                let lt = p_in + p_out;
                if usage == Use::Fit {
                    ll += lt.ln();
                    nobs += 1;
                }
                if store {
                    let pa = norm_cdf(a);
                    let pb = norm_cdf(b);
                    out.resid_h[k] = norm_ppf((0.5 * (pa + pb)).clamp(1e-12, 1.0 - 1e-12));
                }
                let w = if lt > 0.0 { p_in / lt } else { 0.0 };
                let e_eta = mu + sd * mt;
                let v_eta = sv * vt;
                let mut m_up = m;
                let mut p_up = pm;
                let kg: V3 = [pm[0][0] / sv, pm[1][0] / sv, pm[2][0] / sv];
                for i in 0..NS {
                    m_up[i] += kg[i] * (e_eta - mu);
                    for j in 0..NS {
                        p_up[i][j] = pm[i][j] - kg[i] * pm[0][j] + kg[i] * v_eta * kg[j];
                    }
                }
                mix(&mut m, &mut pm, &m_up, &p_up, w);
            }
        }
        if store {
            out.x.push(m);
            out.var_ta.push(pm[0][0]);
        }
        if !m[0].is_finite() || !pm[0][0].is_finite() {
            out.loglik = f64::NEG_INFINITY;
            return out;
        }
    }
    out.loglik = ll;
    out.n_obs = nobs;
    out
}

#[inline]
fn mix(m: &mut V3, pm: &mut M3, m_up: &V3, p_up: &M3, w: f64) {
    if w >= 1.0 - 1e-12 {
        *m = *m_up;
        *pm = *p_up;
        return;
    }
    let mut mm = [0.0; NS];
    for i in 0..NS {
        mm[i] = w * m_up[i] + (1.0 - w) * m[i];
    }
    let mut pp = [[0.0; NS]; NS];
    for i in 0..NS {
        for j in 0..NS {
            let du_i = m_up[i] - mm[i];
            let du_j = m_up[j] - mm[j];
            let d0_i = m[i] - mm[i];
            let d0_j = m[j] - mm[j];
            pp[i][j] = w * (p_up[i][j] + du_i * du_j) + (1.0 - w) * (pm[i][j] + d0_i * d0_j);
        }
    }
    *m = mm;
    *pm = pp;
}

/// Open-loop mean prediction `h` steps ahead from state x at step k (inputs of steps k+1..k+h).
pub fn predict_ahead(p: &Params, d: &FitData, cache: &mut DiscCache, x: [f64; 3], k: usize, h: usize) -> Option<[f64; 3]> {
    let mut m = [x[0], x[1]];
    let fb = (-(h as f64) * d.dt_h / p.get(P::TauB).max(1e-3)).exp();
    let b = p.get(P::BFine) + fb * (x[2] - p.get(P::BFine));
    for j in 1..=h {
        let s = d.steps.get(k + j)?;
        let disc = cache.get(p, s.inp.wind);
        let f = p.forcing(&s.inp);
        m = crate::model::step_mean(disc, p.n(), &m, &f);
    }
    Some([m[0], m[1], b])
}
