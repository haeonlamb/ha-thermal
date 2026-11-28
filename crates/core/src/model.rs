//! Grey-box RC thermal models of one room.
//!
//! State x = [Ta] (1R1C) or [Ta, Tf] (2R2C: room air+furniture in thermostat scale, floor slab).
//! Rates are in 1/h, temperatures in C, time in hours.
//!
//!  dTa = k_fa (Tf - Ta) + k_o (1 + kw v) (To - Ta) + k_b (Tcore - Ta) + k_c (Toth - Ta) + g_s S + w_a
//!  dTf = h u phi(n) - rho k_fa (Tf - Ta)                                                        + w_f
//!  1R1C: dTa = h u phi(n) + [same Ta terms without k_fa]
//!
//! v wind (m/s), S global horizontal irradiance (kW/m^2), u loop-open fraction, n = number of other
//! rooms calling (shared boiler), phi(n) = 1/(1 + beta n). k_b couples to the building core
//! (neighbouring flats + internal gains, lumped into an equivalent core temperature Tcore) and k_c
//! to the other rooms of this flat.

use crate::linalg::Mat;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub const T_REF: f64 = 20.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ModelKind {
    R1C1,
    R1C1WS,
    R2C2,
    R2C2W,
    R2C2WS,
    R2C2WSB,
    R2C2WSBC,
}

impl ModelKind {
    pub fn all() -> Vec<ModelKind> {
        use ModelKind::*;
        vec![R1C1, R1C1WS, R2C2, R2C2W, R2C2WS, R2C2WSB, R2C2WSBC]
    }
    pub fn name(&self) -> &'static str {
        match self {
            ModelKind::R1C1 => "1R1C",
            ModelKind::R1C1WS => "1R1C+wind+solar",
            ModelKind::R2C2 => "2R2C",
            ModelKind::R2C2W => "2R2C+wind",
            ModelKind::R2C2WS => "2R2C+wind+solar",
            ModelKind::R2C2WSB => "2R2C+wind+solar+boiler",
            ModelKind::R2C2WSBC => "2R2C+wind+solar+boiler+coupling",
        }
    }
    pub fn nstate(&self) -> usize {
        match self {
            ModelKind::R1C1 | ModelKind::R1C1WS => 1,
            _ => 2,
        }
    }
    fn has(&self, p: P) -> bool {
        use ModelKind::*;
        match p {
            P::Kfa | P::Rho | P::SigF => self.nstate() == 2,
            P::Kw => matches!(self, R1C1WS | R2C2W | R2C2WS | R2C2WSB | R2C2WSBC),
            P::Gs => matches!(self, R1C1WS | R2C2WS | R2C2WSB | R2C2WSBC),
            P::Beta => matches!(self, R2C2WSB | R2C2WSBC),
            P::Kc => matches!(self, R2C2WSBC),
            _ => true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum P {
    Kfa = 0,
    Rho,
    H,
    Ko,
    Kw,
    Gs,
    Kb,
    Tcore,
    Beta,
    Kc,
    SigA,
    SigF,
    BFine,
    SigFine,
    SigH,
    BAux,
    SigAux,
    SigB,
    TauB,
}

pub const NPARAM: usize = 19;

pub struct Spec {
    pub name: &'static str,
    pub lo: f64,
    pub hi: f64,
    pub log: bool,
    pub init: f64,
}

pub const SPECS: [Spec; NPARAM] = [
    Spec { name: "k_fa", lo: 0.05, hi: 30.0, log: true, init: 1.0 },
    Spec { name: "rho", lo: 0.005, hi: 3.0, log: true, init: 0.3 },
    Spec { name: "h", lo: 0.05, hi: 40.0, log: true, init: 2.0 },
    Spec { name: "k_o", lo: 1e-4, hi: 0.5, log: true, init: 0.01 },
    Spec { name: "kw", lo: 1e-4, hi: 0.5, log: true, init: 0.02 },
    Spec { name: "g_s", lo: 1e-3, hi: 10.0, log: true, init: 0.2 },
    Spec { name: "k_b", lo: 1e-4, hi: 1.0, log: true, init: 0.02 },
    Spec { name: "T_core", lo: 10.0, hi: 32.0, log: false, init: 21.0 },
    Spec { name: "beta", lo: 1e-3, hi: 3.0, log: true, init: 0.2 },
    Spec { name: "k_c", lo: 1e-4, hi: 1.0, log: true, init: 0.02 },
    Spec { name: "sig_a", lo: 1e-3, hi: 2.0, log: true, init: 0.1 },
    Spec { name: "sig_f", lo: 1e-3, hi: 3.0, log: true, init: 0.2 },
    Spec { name: "b_fine", lo: -6.0, hi: 6.0, log: false, init: 1.0 },
    Spec { name: "sig_fine", lo: 0.01, hi: 1.5, log: true, init: 0.15 },
    Spec { name: "sig_h", lo: 0.02, hi: 1.5, log: true, init: 0.2 },
    Spec { name: "b_aux", lo: -6.0, hi: 6.0, log: false, init: 0.5 },
    Spec { name: "sig_aux", lo: 0.01, hi: 1.5, log: true, init: 0.15 },
    Spec { name: "sig_b", lo: 1e-3, hi: 1.0, log: true, init: 0.1 },
    Spec { name: "tau_b", lo: 0.05, hi: 200.0, log: true, init: 3.0 },
];

pub const ALL_P: [P; NPARAM] = [
    P::Kfa,
    P::Rho,
    P::H,
    P::Ko,
    P::Kw,
    P::Gs,
    P::Kb,
    P::Tcore,
    P::Beta,
    P::Kc,
    P::SigA,
    P::SigF,
    P::BFine,
    P::SigFine,
    P::SigH,
    P::BAux,
    P::SigAux,
    P::SigB,
    P::TauB,
];

/// Which measurement channels a room has.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default)]
pub struct Channels {
    pub fine: bool,
    pub aux: bool,
}

/// Physical parameters of a fitted room model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Params {
    pub kind: ModelKind,
    pub v: Vec<f64>,
}

impl Params {
    pub fn get(&self, p: P) -> f64 {
        self.v[p as usize]
    }
    pub fn set(&mut self, p: P, x: f64) {
        self.v[p as usize] = x;
    }
    pub fn defaults(kind: ModelKind) -> Params {
        let mut v: Vec<f64> = SPECS.iter().map(|s| s.init).collect();
        for p in ALL_P {
            if !kind.has(p) && !is_meas(p) && p != P::Tcore {
                v[p as usize] = 0.0;
            }
        }
        Params { kind, v }
    }

    /// Indices of free parameters for this model + channels.
    pub fn free(kind: ModelKind, ch: Channels) -> Vec<P> {
        ALL_P
            .iter()
            .copied()
            .filter(|&p| match p {
                P::BFine | P::SigFine | P::SigB | P::TauB => ch.fine,
                P::BAux | P::SigAux => ch.aux,
                P::SigH => true,
                _ => kind.has(p),
            })
            .collect()
    }

    pub fn to_theta(&self, free: &[P]) -> Vec<f64> {
        free.iter()
            .map(|&p| {
                let s = &SPECS[p as usize];
                let x = self.get(p).clamp(s.lo + 1e-12 * (s.hi - s.lo), s.hi - 1e-12 * (s.hi - s.lo));
                let z = if s.log { (x.ln() - s.lo.ln()) / (s.hi.ln() - s.lo.ln()) } else { (x - s.lo) / (s.hi - s.lo) };
                let z = z.clamp(1e-9, 1.0 - 1e-9);
                (z / (1.0 - z)).ln()
            })
            .collect()
    }

    pub fn from_theta(kind: ModelKind, base: &Params, free: &[P], th: &[f64]) -> Params {
        let mut p = base.clone();
        p.kind = kind;
        for (&k, &t) in free.iter().zip(th) {
            let s = &SPECS[k as usize];
            let z = 1.0 / (1.0 + (-t.clamp(-40.0, 40.0)).exp());
            let x = if s.log { (s.lo.ln() + z * (s.hi.ln() - s.lo.ln())).exp() } else { s.lo + z * (s.hi - s.lo) };
            p.set(k, x);
        }
        p
    }

    /// Derivative dx/dtheta at the current value (for delta-method standard errors).
    pub fn dx_dtheta(&self, p: P) -> f64 {
        let s = &SPECS[p as usize];
        let x = self.get(p);
        if s.log {
            let z = (x.ln() - s.lo.ln()) / (s.hi.ln() - s.lo.ln());
            x * (s.hi.ln() - s.lo.ln()) * z * (1.0 - z)
        } else {
            let z = (x - s.lo) / (s.hi - s.lo);
            (s.hi - s.lo) * z * (1.0 - z)
        }
    }

    pub fn n(&self) -> usize {
        self.kind.nstate()
    }

    /// Continuous-time system matrix for wind speed v.
    pub fn a_matrix(&self, v: f64) -> Mat {
        let ko = self.get(P::Ko) * (1.0 + self.get(P::Kw) * v.max(0.0));
        let leak = ko + self.get(P::Kb) + self.get(P::Kc);
        if self.n() == 1 {
            Mat::from_rows(&[&[-leak]])
        } else {
            let kfa = self.get(P::Kfa);
            let rk = self.get(P::Rho) * kfa;
            Mat::from_rows(&[&[-(kfa + leak), kfa], &[rk, -rk]])
        }
    }

    pub fn phi(&self, n_other: f64) -> f64 {
        1.0 / (1.0 + self.get(P::Beta) * n_other.max(0.0))
    }

    /// Forcing vector f such that dx/dt = A x + f.
    pub fn forcing(&self, inp: &Input) -> [f64; 2] {
        let ko = self.get(P::Ko) * (1.0 + self.get(P::Kw) * inp.wind.max(0.0));
        let heat = self.get(P::H) * inp.u * self.phi(inp.n_other);
        let toth = if inp.t_oth.is_finite() { inp.t_oth } else { T_REF };
        let air = ko * inp.t_out + self.get(P::Kb) * self.get(P::Tcore) + self.get(P::Kc) * toth + self.get(P::Gs) * inp.solar.max(0.0);
        if self.n() == 1 { [air + heat, 0.0] } else { [air, heat] }
    }
}

pub fn is_meas(p: P) -> bool {
    matches!(p, P::BFine | P::SigFine | P::SigH | P::BAux | P::SigAux | P::SigB | P::TauB)
}

/// Exogenous input over one step (held constant).
#[derive(Debug, Clone, Copy, Default)]
pub struct Input {
    pub u: f64,
    pub t_out: f64,
    pub wind: f64,
    pub solar: f64,
    pub n_other: f64,
    pub t_oth: f64,
}

/// Discretised system for a step of `dt_h` hours.
#[derive(Debug, Clone)]
pub struct Disc {
    pub phi: [[f64; 2]; 2],
    pub psi: [[f64; 2]; 2],
    pub q: [[f64; 2]; 2],
}

pub fn discretize(p: &Params, wind: f64, dt_h: f64, with_q: bool) -> Disc {
    if let Some(d) = discretize_closed(p, wind, dt_h, with_q) {
        return d;
    }
    discretize_generic(p, wind, dt_h, with_q)
}

/// Closed-form discretisation through the (real, distinct) eigen-decomposition of A.
pub fn discretize_closed(p: &Params, wind: f64, dt_h: f64, with_q: bool) -> Option<Disc> {
    let a = p.a_matrix(wind);
    let qc = [p.get(P::SigA).powi(2), p.get(P::SigF).powi(2)];
    let mut d = Disc { phi: [[0.0; 2]; 2], psi: [[0.0; 2]; 2], q: [[0.0; 2]; 2] };
    let ex = |l: f64| (l * dt_h).exp();
    let int = |l: f64| if (l * dt_h).abs() < 1e-8 { dt_h } else { ((l * dt_h).exp() - 1.0) / l };
    if p.n() == 1 {
        let l = a[(0, 0)];
        d.phi[0][0] = ex(l);
        d.psi[0][0] = int(l);
        if with_q {
            d.q[0][0] = qc[0] * int(2.0 * l);
        }
        return Some(d);
    }
    let (a00, a01, a10, a11) = (a[(0, 0)], a[(0, 1)], a[(1, 0)], a[(1, 1)]);
    let tr = a00 + a11;
    let det = a00 * a11 - a01 * a10;
    let disc = tr * tr / 4.0 - det;
    if disc <= 1e-14 || a01.abs() < 1e-14 {
        return None;
    }
    let sq = disc.sqrt();
    let l = [tr / 2.0 - sq, tr / 2.0 + sq];
    // eigenvectors v_k = [a01, l_k - a00]
    let v = [[a01, a01], [l[0] - a00, l[1] - a00]];
    let dv = v[0][0] * v[1][1] - v[0][1] * v[1][0];
    if dv.abs() < 1e-300 {
        return None;
    }
    let vi = [[v[1][1] / dv, -v[0][1] / dv], [-v[1][0] / dv, v[0][0] / dv]];
    let e = [ex(l[0]), ex(l[1])];
    let g = [int(l[0]), int(l[1])];
    for i in 0..2 {
        for j in 0..2 {
            d.phi[i][j] = v[i][0] * e[0] * vi[0][j] + v[i][1] * e[1] * vi[1][j];
            d.psi[i][j] = v[i][0] * g[0] * vi[0][j] + v[i][1] * g[1] * vi[1][j];
        }
    }
    if with_q {
        // M = V^-1 Qc V^-T, scaled elementwise
        let mut m = [[0.0; 2]; 2];
        for i in 0..2 {
            for j in 0..2 {
                let s = vi[i][0] * qc[0] * vi[j][0] + vi[i][1] * qc[1] * vi[j][1];
                m[i][j] = s * int(l[i] + l[j]);
            }
        }
        for i in 0..2 {
            for j in 0..2 {
                let mut s = 0.0;
                for a in 0..2 {
                    for b in 0..2 {
                        s += v[i][a] * m[a][b] * v[j][b];
                    }
                }
                d.q[i][j] = s;
            }
        }
        let o = 0.5 * (d.q[0][1] + d.q[1][0]);
        d.q[0][1] = o;
        d.q[1][0] = o;
    }
    Some(d)
}

pub fn discretize_generic(p: &Params, wind: f64, dt_h: f64, with_q: bool) -> Disc {
    let n = p.n();
    let a = p.a_matrix(wind);
    // [[A, I],[0,0]] -> [[Phi, Psi],[0, I]]
    let mut m = Mat::zeros(2 * n, 2 * n);
    for i in 0..n {
        for j in 0..n {
            m[(i, j)] = a[(i, j)] * dt_h;
        }
        m[(i, n + i)] = dt_h;
    }
    let e = m.expm();
    let mut d = Disc { phi: [[0.0; 2]; 2], psi: [[0.0; 2]; 2], q: [[0.0; 2]; 2] };
    for i in 0..n {
        for j in 0..n {
            d.phi[i][j] = e[(i, j)];
            d.psi[i][j] = e[(i, n + j)];
        }
    }
    if with_q {
        // Van Loan: [[-A, Qc],[0, A^T]] dt
        let qc = [p.get(P::SigA).powi(2), p.get(P::SigF).powi(2)];
        let mut v = Mat::zeros(2 * n, 2 * n);
        for i in 0..n {
            for j in 0..n {
                v[(i, j)] = -a[(i, j)] * dt_h;
                v[(n + i, n + j)] = a[(j, i)] * dt_h;
            }
            v[(i, n + i)] = qc[i] * dt_h;
        }
        let ev = v.expm();
        // Qd = G22^T G12
        for i in 0..n {
            for j in 0..n {
                let mut s = 0.0;
                for k in 0..n {
                    s += ev[(n + k, n + i)] * ev[(k, n + j)];
                }
                d.q[i][j] = s;
            }
        }
        // symmetrize
        if n == 2 {
            let o = 0.5 * (d.q[0][1] + d.q[1][0]);
            d.q[0][1] = o;
            d.q[1][0] = o;
        }
    }
    d
}

/// Cache of discretisations by wind bin (0.25 m/s).
pub struct DiscCache {
    pub dt_h: f64,
    pub with_q: bool,
    map: HashMap<i32, Disc>,
    single: Option<Disc>,
}

impl DiscCache {
    pub fn new(dt_h: f64, with_q: bool) -> DiscCache {
        DiscCache { dt_h, with_q, map: HashMap::new(), single: None }
    }
    pub fn get(&mut self, p: &Params, wind: f64) -> &Disc {
        if p.get(P::Kw) == 0.0 || p.get(P::Ko) == 0.0 {
            if self.single.is_none() {
                self.single = Some(discretize(p, 0.0, self.dt_h, self.with_q));
            }
            return self.single.as_ref().unwrap();
        }
        let key = (wind.max(0.0) * 4.0).round() as i32;
        let (dt, wq) = (self.dt_h, self.with_q);
        self.map.entry(key).or_insert_with(|| discretize(p, key as f64 / 4.0, dt, wq))
    }
}

/// Deterministic mean propagation of one step.
#[inline]
pub fn step_mean(d: &Disc, n: usize, x: &[f64; 2], f: &[f64; 2]) -> [f64; 2] {
    let mut y = [0.0; 2];
    for i in 0..n {
        let mut s = 0.0;
        for j in 0..n {
            s += d.phi[i][j] * x[j] + d.psi[i][j] * f[j];
        }
        y[i] = s;
    }
    y
}

/// Steady state x* = -A^{-1} f for constant inputs.
pub fn steady_state(p: &Params, inp: &Input) -> [f64; 2] {
    let a = p.a_matrix(inp.wind);
    let f = p.forcing(inp);
    let n = p.n();
    let fv: Vec<f64> = f[..n].iter().map(|x| -x).collect();
    match a.solve(&fv) {
        Some(x) => {
            let mut o = [0.0; 2];
            o[..n].copy_from_slice(&x[..n]);
            if n == 1 {
                o[1] = o[0];
            }
            o
        }
        None => [f64::NAN; 2],
    }
}

/// Time constants (hours) from the eigenvalues of A at wind v (sorted fast, slow).
pub fn time_constants(p: &Params, v: f64) -> Vec<f64> {
    let a = p.a_matrix(v);
    if p.n() == 1 {
        return vec![-1.0 / a[(0, 0)]];
    }
    let tr = a[(0, 0)] + a[(1, 1)];
    let det = a[(0, 0)] * a[(1, 1)] - a[(0, 1)] * a[(1, 0)];
    let disc = (tr * tr / 4.0 - det).max(0.0).sqrt();
    let l1 = tr / 2.0 - disc;
    let l2 = tr / 2.0 + disc;
    let mut t = vec![-1.0 / l1, -1.0 / l2];
    t.sort_by(|a, b| a.partial_cmp(b).unwrap());
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discretisation_matches_euler_small_step() {
        let mut p = Params::defaults(ModelKind::R2C2WS);
        p.set(P::Kfa, 1.5);
        p.set(P::Rho, 0.2);
        p.set(P::H, 3.0);
        let inp = Input { u: 1.0, t_out: 0.0, wind: 3.0, solar: 0.2, n_other: 0.0, t_oth: 20.0 };
        let d = discretize(&p, 3.0, 1.0 / 60.0, true);
        let x0 = [20.0, 22.0];
        let f = p.forcing(&inp);
        let x1 = step_mean(&d, 2, &x0, &f);
        // Euler with tiny steps
        let a = p.a_matrix(3.0);
        let mut x = x0;
        let h = 1.0 / 60.0 / 1000.0;
        for _ in 0..1000 {
            let dx0 = a[(0, 0)] * x[0] + a[(0, 1)] * x[1] + f[0];
            let dx1 = a[(1, 0)] * x[0] + a[(1, 1)] * x[1] + f[1];
            x[0] += h * dx0;
            x[1] += h * dx1;
        }
        assert!((x[0] - x1[0]).abs() < 1e-6 && (x[1] - x1[1]).abs() < 1e-6);
        assert!(d.q[0][0] > 0.0 && d.q[1][1] > 0.0);
        let g = discretize_generic(&p, 3.0, 0.25, true);
        let c = discretize_closed(&p, 3.0, 0.25, true).unwrap();
        for i in 0..2 {
            for j in 0..2 {
                assert!((g.phi[i][j] - c.phi[i][j]).abs() < 1e-10);
                assert!((g.psi[i][j] - c.psi[i][j]).abs() < 1e-10);
                assert!((g.q[i][j] - c.q[i][j]).abs() < 1e-10, "{:?} {:?}", g.q, c.q);
            }
        }
        let ss = steady_state(&p, &inp);
        let xs = step_mean(&d, 2, &ss, &f);
        assert!((xs[0] - ss[0]).abs() < 1e-9);
        let th = p.to_theta(&Params::free(p.kind, Channels { fine: true, aux: false }));
        let back = Params::from_theta(p.kind, &p, &Params::free(p.kind, Channels { fine: true, aux: false }), &th);
        assert!((back.get(P::Kfa) - 1.5).abs() < 1e-6);
    }
}
