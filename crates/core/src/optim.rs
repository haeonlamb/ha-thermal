//! Derivative-free optimisers: CMA-ES (Hansen's (mu/mu_w, lambda) with rank-one and rank-mu
//! updates, IPOP restarts) and Nelder-Mead for local polishing. Deterministic given a seed.

use crate::linalg::{Mat, sym_eigen};
use crate::rng::Rng;
use rayon::prelude::*;

#[derive(Debug, Clone)]
pub struct OptResult {
    pub x: Vec<f64>,
    pub f: f64,
    pub evals: usize,
    pub history: Vec<f64>,
}

#[derive(Debug, Clone)]
pub struct CmaOpts {
    pub sigma0: f64,
    pub max_evals: usize,
    pub lambda: Option<usize>,
    pub tol_f: f64,
    pub seed: u64,
    pub parallel: bool,
}

impl Default for CmaOpts {
    fn default() -> Self {
        CmaOpts { sigma0: 0.8, max_evals: 4000, lambda: None, tol_f: 1e-7, seed: 1, parallel: false }
    }
}

pub fn cmaes<F>(f: &F, x0: &[f64], o: &CmaOpts) -> OptResult
where
    F: Fn(&[f64]) -> f64 + Sync,
{
    let n = x0.len();
    let nf = n as f64;
    let lambda = o.lambda.unwrap_or(4 + (3.0 * nf.ln()).floor() as usize).max(4);
    let mu = lambda / 2;
    let mut w: Vec<f64> = (0..mu).map(|i| ((lambda as f64 + 1.0) / 2.0).ln() - ((i + 1) as f64).ln()).collect();
    let sw: f64 = w.iter().sum();
    w.iter_mut().for_each(|x| *x /= sw);
    let mueff = 1.0 / w.iter().map(|x| x * x).sum::<f64>();
    let cc = (4.0 + mueff / nf) / (nf + 4.0 + 2.0 * mueff / nf);
    let cs = (mueff + 2.0) / (nf + mueff + 5.0);
    let c1 = 2.0 / ((nf + 1.3).powi(2) + mueff);
    let cmu = (1.0 - c1).min(2.0 * (mueff - 2.0 + 1.0 / mueff) / ((nf + 2.0).powi(2) + mueff));
    let damps = 1.0 + 2.0 * (0.0f64).max(((mueff - 1.0) / (nf + 1.0)).sqrt() - 1.0) + cs;
    let chin = nf.sqrt() * (1.0 - 1.0 / (4.0 * nf) + 1.0 / (21.0 * nf * nf));

    let mut rng = Rng::new(o.seed);
    let mut xm = x0.to_vec();
    let mut sigma = o.sigma0;
    let mut pc = vec![0.0; n];
    let mut ps = vec![0.0; n];
    let mut c = Mat::eye(n);
    let mut b = Mat::eye(n);
    let mut dvec = vec![1.0; n];
    let mut evals = 0usize;
    let mut best_x = x0.to_vec();
    let mut best_f = f(x0);
    evals += 1;
    let mut history = vec![best_f];
    let mut eigen_counter = 0usize;
    let mut stall = 0usize;
    let mut last_best = best_f;
    while evals + lambda <= o.max_evals {
        // sample
        let mut zs = Vec::with_capacity(lambda);
        let mut xs = Vec::with_capacity(lambda);
        for _ in 0..lambda {
            let z: Vec<f64> = (0..n).map(|_| rng.normal()).collect();
            let mut y = vec![0.0; n];
            for i in 0..n {
                let mut s = 0.0;
                for j in 0..n {
                    s += b[(i, j)] * dvec[j] * z[j];
                }
                y[i] = s;
            }
            let x: Vec<f64> = (0..n).map(|i| xm[i] + sigma * y[i]).collect();
            zs.push(z);
            xs.push(x);
        }
        let fs: Vec<f64> = if o.parallel { xs.par_iter().map(|x| f(x)).collect() } else { xs.iter().map(|x| f(x)).collect() };
        evals += lambda;
        let mut idx: Vec<usize> = (0..lambda).collect();
        idx.sort_by(|&a, &b2| {
            let fa = if fs[a].is_finite() { fs[a] } else { f64::INFINITY };
            let fb = if fs[b2].is_finite() { fs[b2] } else { f64::INFINITY };
            fa.partial_cmp(&fb).unwrap()
        });
        if fs[idx[0]] < best_f {
            best_f = fs[idx[0]];
            best_x = xs[idx[0]].clone();
        }
        history.push(best_f);
        let old = xm.clone();
        for i in 0..n {
            xm[i] = (0..mu).map(|k| w[k] * xs[idx[k]][i]).sum();
        }
        // y_w = (xm - old)/sigma
        let yw: Vec<f64> = (0..n).map(|i| (xm[i] - old[i]) / sigma).collect();
        // C^{-1/2} y_w = B D^{-1} B^T y_w
        let mut bty = vec![0.0; n];
        for j in 0..n {
            bty[j] = (0..n).map(|i| b[(i, j)] * yw[i]).sum::<f64>() / dvec[j];
        }
        let mut cinv_y = vec![0.0; n];
        for i in 0..n {
            cinv_y[i] = (0..n).map(|j| b[(i, j)] * bty[j]).sum();
        }
        for i in 0..n {
            ps[i] = (1.0 - cs) * ps[i] + (cs * (2.0 - cs) * mueff).sqrt() * cinv_y[i];
        }
        let psn = ps.iter().map(|x| x * x).sum::<f64>().sqrt();
        let generation = (evals / lambda) as f64;
        let hsig = psn / (1.0 - (1.0 - cs).powf(2.0 * generation)).sqrt() / chin < 1.4 + 2.0 / (nf + 1.0);
        let hs = if hsig { 1.0 } else { 0.0 };
        for i in 0..n {
            pc[i] = (1.0 - cc) * pc[i] + hs * (cc * (2.0 - cc) * mueff).sqrt() * yw[i];
        }
        // covariance update
        let mut cnew = c.scale(1.0 - c1 - cmu);
        for i in 0..n {
            for j in 0..n {
                let mut rank_mu = 0.0;
                for k in 0..mu {
                    let yi = (xs[idx[k]][i] - old[i]) / sigma;
                    let yj = (xs[idx[k]][j] - old[j]) / sigma;
                    rank_mu += w[k] * yi * yj;
                }
                cnew[(i, j)] += c1 * (pc[i] * pc[j] + (1.0 - hs) * cc * (2.0 - cc) * c[(i, j)]) + cmu * rank_mu;
            }
        }
        c = cnew;
        c.symmetrize();
        sigma *= ((cs / damps) * (psn / chin - 1.0)).exp();
        sigma = sigma.min(1e3);
        eigen_counter += lambda;
        if eigen_counter as f64 > lambda as f64 / (c1 + cmu) / nf / 10.0 {
            eigen_counter = 0;
            let (ev, vecs) = sym_eigen(&c);
            b = vecs;
            dvec = ev.iter().map(|e| e.max(1e-20).sqrt()).collect();
        }
        // termination
        if (last_best - best_f).abs() < o.tol_f * (1.0 + best_f.abs()) {
            stall += 1;
        } else {
            stall = 0;
            last_best = best_f;
        }
        let fs_range = fs[idx[lambda - 1]] - fs[idx[0]];
        if (stall > 10 + (30.0 * nf / lambda as f64) as usize && fs_range.abs() < 1e-6 * (1.0 + best_f.abs()))
            || sigma * dvec.iter().cloned().fold(0.0, f64::max) < 1e-8
        {
            break;
        }
    }
    OptResult { x: best_x, f: best_f, evals, history }
}

/// IPOP-CMA-ES: restarts with doubled population from perturbed starting points.
pub fn cmaes_restarts<F>(f: &F, x0: &[f64], o: &CmaOpts, restarts: usize) -> OptResult
where
    F: Fn(&[f64]) -> f64 + Sync,
{
    let n = x0.len();
    let base_lambda = o.lambda.unwrap_or(4 + (3.0 * (n as f64).ln()).floor() as usize);
    let mut best: Option<OptResult> = None;
    let mut rng = Rng::new(o.seed ^ 0x5151);
    let mut total = 0;
    for r in 0..=restarts {
        let start: Vec<f64> = if r == 0 {
            x0.to_vec()
        } else if let Some(b) = &best {
            if r % 2 == 1 { b.x.iter().map(|v| v + 0.5 * rng.normal()).collect() } else { x0.iter().map(|v| v + 1.5 * rng.normal()).collect() }
        } else {
            x0.to_vec()
        };
        let opts = CmaOpts { lambda: Some(base_lambda * (1 << r.min(3))), seed: o.seed.wrapping_add(r as u64 * 7919), ..o.clone() };
        let res = cmaes(f, &start, &opts);
        total += res.evals;
        if best.as_ref().is_none_or(|b| res.f < b.f) {
            best = Some(res);
        }
    }
    let mut b = best.unwrap();
    b.evals = total;
    b
}

/// Nelder-Mead simplex minimiser.
pub fn nelder_mead<F>(f: &F, x0: &[f64], step: f64, max_evals: usize, tol: f64) -> OptResult
where
    F: Fn(&[f64]) -> f64,
{
    let n = x0.len();
    let mut simplex: Vec<Vec<f64>> = vec![x0.to_vec()];
    for i in 0..n {
        let mut x = x0.to_vec();
        x[i] += step;
        simplex.push(x);
    }
    let mut fv: Vec<f64> = simplex.iter().map(|x| sanitize(f(x))).collect();
    let mut evals = n + 1;
    let mut history = Vec::new();
    while evals < max_evals {
        let mut idx: Vec<usize> = (0..=n).collect();
        idx.sort_by(|&a, &b| fv[a].partial_cmp(&fv[b]).unwrap());
        simplex = idx.iter().map(|&i| simplex[i].clone()).collect();
        fv = idx.iter().map(|&i| fv[i]).collect();
        history.push(fv[0]);
        if (fv[n] - fv[0]).abs() < tol * (1.0 + fv[0].abs()) {
            break;
        }
        let cen: Vec<f64> = (0..n).map(|j| simplex[..n].iter().map(|x| x[j]).sum::<f64>() / n as f64).collect();
        let xr: Vec<f64> = (0..n).map(|j| cen[j] + (cen[j] - simplex[n][j])).collect();
        let fr = sanitize(f(&xr));
        evals += 1;
        if fr < fv[0] {
            let xe: Vec<f64> = (0..n).map(|j| cen[j] + 2.0 * (cen[j] - simplex[n][j])).collect();
            let fe = sanitize(f(&xe));
            evals += 1;
            if fe < fr {
                simplex[n] = xe;
                fv[n] = fe;
            } else {
                simplex[n] = xr;
                fv[n] = fr;
            }
        } else if fr < fv[n - 1] {
            simplex[n] = xr;
            fv[n] = fr;
        } else {
            let (xc, fc) = if fr < fv[n] {
                let xc: Vec<f64> = (0..n).map(|j| cen[j] + 0.5 * (xr[j] - cen[j])).collect();
                let fc = sanitize(f(&xc));
                (xc, fc)
            } else {
                let xc: Vec<f64> = (0..n).map(|j| cen[j] + 0.5 * (simplex[n][j] - cen[j])).collect();
                let fc = sanitize(f(&xc));
                (xc, fc)
            };
            evals += 1;
            if fc < fv[n].min(fr) {
                simplex[n] = xc;
                fv[n] = fc;
            } else {
                for i in 1..=n {
                    for j in 0..n {
                        simplex[i][j] = simplex[0][j] + 0.5 * (simplex[i][j] - simplex[0][j]);
                    }
                    fv[i] = sanitize(f(&simplex[i]));
                }
                evals += n;
            }
        }
    }
    let mut bi = 0;
    for i in 0..=n {
        if fv[i] < fv[bi] {
            bi = i;
        }
    }
    OptResult { x: simplex[bi].clone(), f: fv[bi], evals, history }
}

fn sanitize(v: f64) -> f64 {
    if v.is_finite() { v } else { 1e300 }
}

/// Central-difference Hessian.
pub fn hessian<F>(f: &F, x: &[f64], h: f64) -> Mat
where
    F: Fn(&[f64]) -> f64 + Sync,
{
    let n = x.len();
    let f0 = f(x);
    let pairs: Vec<(usize, usize)> = (0..n).flat_map(|i| (i..n).map(move |j| (i, j))).collect();
    let vals: Vec<((usize, usize), f64)> = pairs
        .par_iter()
        .map(|&(i, j)| {
            let ev = |di: f64, dj: f64| {
                let mut y = x.to_vec();
                y[i] += di;
                y[j] += dj;
                f(&y)
            };
            let v = if i == j { (ev(h, 0.0) - 2.0 * f0 + ev(-h, 0.0)) / (h * h) } else { (ev(h, h) - ev(h, -h) - ev(-h, h) + ev(-h, -h)) / (4.0 * h * h) };
            ((i, j), v)
        })
        .collect();
    let mut m = Mat::zeros(n, n);
    for ((i, j), v) in vals {
        m[(i, j)] = v;
        m[(j, i)] = v;
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rosen(x: &[f64]) -> f64 {
        (0..x.len() - 1).map(|i| 100.0 * (x[i + 1] - x[i] * x[i]).powi(2) + (1.0 - x[i]).powi(2)).sum()
    }

    #[test]
    fn cma_and_nm_minimise() {
        let r = cmaes(&rosen, &[-1.0, 1.5, 0.5, -0.5], &CmaOpts { max_evals: 20_000, ..Default::default() });
        assert!(r.f < 1e-6, "cma f={}", r.f);
        let q = |x: &[f64]| (x[0] - 3.0).powi(2) + 2.0 * (x[1] + 1.0).powi(2);
        let n = nelder_mead(&q, &[0.0, 0.0], 1.0, 2000, 1e-12);
        assert!((n.x[0] - 3.0).abs() < 1e-4 && (n.x[1] + 1.0).abs() < 1e-4);
        let h = hessian(&q, &[3.0, -1.0], 1e-3);
        assert!((h[(0, 0)] - 2.0).abs() < 1e-4 && (h[(1, 1)] - 4.0).abs() < 1e-4);
    }
}
