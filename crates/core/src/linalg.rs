//! Minimal dense linear algebra for the small matrices used by the thermal models
//! (state dimension <= 3, Van Loan blocks <= 6, CMA-ES dimension <= ~24).

use std::ops::{Index, IndexMut};

#[derive(Clone, Debug, PartialEq)]
pub struct Mat {
    pub r: usize,
    pub c: usize,
    pub d: Vec<f64>,
}

impl Index<(usize, usize)> for Mat {
    type Output = f64;
    fn index(&self, (i, j): (usize, usize)) -> &f64 {
        &self.d[i * self.c + j]
    }
}

impl IndexMut<(usize, usize)> for Mat {
    fn index_mut(&mut self, (i, j): (usize, usize)) -> &mut f64 {
        &mut self.d[i * self.c + j]
    }
}

impl Mat {
    pub fn zeros(r: usize, c: usize) -> Mat {
        Mat { r, c, d: vec![0.0; r * c] }
    }

    pub fn eye(n: usize) -> Mat {
        let mut m = Mat::zeros(n, n);
        for i in 0..n {
            m[(i, i)] = 1.0;
        }
        m
    }

    pub fn from_rows(rows: &[&[f64]]) -> Mat {
        let r = rows.len();
        let c = rows[0].len();
        let mut m = Mat::zeros(r, c);
        for (i, row) in rows.iter().enumerate() {
            for (j, v) in row.iter().enumerate() {
                m[(i, j)] = *v;
            }
        }
        m
    }

    pub fn t(&self) -> Mat {
        let mut m = Mat::zeros(self.c, self.r);
        for i in 0..self.r {
            for j in 0..self.c {
                m[(j, i)] = self[(i, j)];
            }
        }
        m
    }

    pub fn mul(&self, o: &Mat) -> Mat {
        assert_eq!(self.c, o.r);
        let mut m = Mat::zeros(self.r, o.c);
        for i in 0..self.r {
            for k in 0..self.c {
                let a = self[(i, k)];
                if a == 0.0 {
                    continue;
                }
                for j in 0..o.c {
                    m.d[i * o.c + j] += a * o.d[k * o.c + j];
                }
            }
        }
        m
    }

    pub fn mul_vec(&self, v: &[f64]) -> Vec<f64> {
        (0..self.r).map(|i| (0..self.c).map(|j| self[(i, j)] * v[j]).sum()).collect()
    }

    pub fn add(&self, o: &Mat) -> Mat {
        let mut m = self.clone();
        for (a, b) in m.d.iter_mut().zip(&o.d) {
            *a += b;
        }
        m
    }

    pub fn sub(&self, o: &Mat) -> Mat {
        let mut m = self.clone();
        for (a, b) in m.d.iter_mut().zip(&o.d) {
            *a -= b;
        }
        m
    }

    pub fn scale(&self, s: f64) -> Mat {
        let mut m = self.clone();
        for a in m.d.iter_mut() {
            *a *= s;
        }
        m
    }

    pub fn norm1(&self) -> f64 {
        (0..self.c).map(|j| (0..self.r).map(|i| self[(i, j)].abs()).sum::<f64>()).fold(0.0, f64::max)
    }

    /// Gauss-Jordan inverse with partial pivoting.
    pub fn inverse(&self) -> Option<Mat> {
        assert_eq!(self.r, self.c);
        let n = self.r;
        let mut a = self.clone();
        let mut inv = Mat::eye(n);
        for col in 0..n {
            let mut piv = col;
            let mut best = a[(col, col)].abs();
            for row in col + 1..n {
                if a[(row, col)].abs() > best {
                    best = a[(row, col)].abs();
                    piv = row;
                }
            }
            if best < 1e-300 {
                return None;
            }
            if piv != col {
                for j in 0..n {
                    a.d.swap(col * n + j, piv * n + j);
                    inv.d.swap(col * n + j, piv * n + j);
                }
            }
            let p = a[(col, col)];
            for j in 0..n {
                a[(col, j)] /= p;
                inv[(col, j)] /= p;
            }
            for row in 0..n {
                if row != col {
                    let f = a[(row, col)];
                    if f != 0.0 {
                        for j in 0..n {
                            a.d[row * n + j] -= f * a.d[col * n + j];
                            inv.d[row * n + j] -= f * inv.d[col * n + j];
                        }
                    }
                }
            }
        }
        Some(inv)
    }

    /// Solve A x = b.
    pub fn solve(&self, b: &[f64]) -> Option<Vec<f64>> {
        Some(self.inverse()?.mul_vec(b))
    }

    /// Matrix exponential by scaling-and-squaring with a degree-8 Taylor/Pade-free
    /// series (adequate for the well-conditioned small matrices used here).
    pub fn expm(&self) -> Mat {
        assert_eq!(self.r, self.c);
        let n = self.r;
        let nrm = self.norm1();
        let mut s = 0i32;
        if nrm > 0.5 {
            s = (nrm / 0.5).log2().ceil() as i32;
        }
        let a = self.scale(1.0 / 2f64.powi(s));
        // Pade(6,6)
        let c =
            [1.0, 0.5, 0.113_636_363_636_363_64, 0.015_151_515_151_515_152, 0.001_262_626_262_626_262_6, 6.313_131_313_131_313e-5, 1.503_126_503_126_503e-6];
        let a2 = a.mul(&a);
        let a4 = a2.mul(&a2);
        let a6 = a4.mul(&a2);
        let i = Mat::eye(n);
        let u = a.mul(&i.scale(c[1]).add(&a2.scale(c[3])).add(&a4.scale(c[5])));
        let v = i.scale(c[0]).add(&a2.scale(c[2])).add(&a4.scale(c[4])).add(&a6.scale(c[6]));
        let p = v.add(&u);
        let q = v.sub(&u);
        let mut r = q.inverse().expect("expm pade denominator singular").mul(&p);
        for _ in 0..s {
            r = r.mul(&r);
        }
        r
    }

    /// Cholesky factor L (lower) of a symmetric positive definite matrix.
    pub fn cholesky(&self) -> Option<Mat> {
        let n = self.r;
        let mut l = Mat::zeros(n, n);
        for i in 0..n {
            for j in 0..=i {
                let mut s = self[(i, j)];
                for k in 0..j {
                    s -= l[(i, k)] * l[(j, k)];
                }
                if i == j {
                    if s <= 0.0 {
                        return None;
                    }
                    l[(i, i)] = s.sqrt();
                } else {
                    l[(i, j)] = s / l[(j, j)];
                }
            }
        }
        Some(l)
    }

    pub fn symmetrize(&mut self) {
        for i in 0..self.r {
            for j in 0..i {
                let v = 0.5 * (self[(i, j)] + self[(j, i)]);
                self[(i, j)] = v;
                self[(j, i)] = v;
            }
        }
    }
}

/// Jacobi eigen-decomposition of a symmetric matrix: returns (eigenvalues, eigenvectors as columns).
pub fn sym_eigen(a: &Mat) -> (Vec<f64>, Mat) {
    let n = a.r;
    let mut m = a.clone();
    let mut v = Mat::eye(n);
    for _sweep in 0..100 {
        let mut off = 0.0;
        for i in 0..n {
            for j in i + 1..n {
                off += m[(i, j)] * m[(i, j)];
            }
        }
        if off < 1e-22 {
            break;
        }
        for p in 0..n {
            for q in p + 1..n {
                let apq = m[(p, q)];
                if apq.abs() < 1e-300 {
                    continue;
                }
                let app = m[(p, p)];
                let aqq = m[(q, q)];
                let theta = (aqq - app) / (2.0 * apq);
                let t = theta.signum() / (theta.abs() + (theta * theta + 1.0).sqrt());
                let t = if theta == 0.0 { 1.0 } else { t };
                let c = 1.0 / (t * t + 1.0).sqrt();
                let s = t * c;
                for k in 0..n {
                    let mkp = m[(k, p)];
                    let mkq = m[(k, q)];
                    m[(k, p)] = c * mkp - s * mkq;
                    m[(k, q)] = s * mkp + c * mkq;
                }
                for k in 0..n {
                    let mpk = m[(p, k)];
                    let mqk = m[(q, k)];
                    m[(p, k)] = c * mpk - s * mqk;
                    m[(q, k)] = s * mpk + c * mqk;
                }
                for k in 0..n {
                    let vkp = v[(k, p)];
                    let vkq = v[(k, q)];
                    v[(k, p)] = c * vkp - s * vkq;
                    v[(k, q)] = s * vkp + c * vkq;
                }
            }
        }
    }
    ((0..n).map(|i| m[(i, i)]).collect(), v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expm_diag_and_rotation() {
        let a = Mat::from_rows(&[&[-1.0, 0.0], &[0.0, -2.0]]);
        let e = a.expm();
        assert!((e[(0, 0)] - (-1f64).exp()).abs() < 1e-12);
        assert!((e[(1, 1)] - (-2f64).exp()).abs() < 1e-12);
        let th = 1.3;
        let r = Mat::from_rows(&[&[0.0, -th], &[th, 0.0]]).expm();
        assert!((r[(0, 0)] - th.cos()).abs() < 1e-11);
        assert!((r[(1, 0)] - th.sin()).abs() < 1e-11);
        let big = Mat::from_rows(&[&[-30.0, 5.0], &[2.0, -8.0]]).expm();
        assert!(big.d.iter().all(|v| v.is_finite() && v.abs() < 1.0));
    }

    #[test]
    fn inverse_and_eigen() {
        let a = Mat::from_rows(&[&[4.0, 1.0, 0.5], &[1.0, 3.0, 0.2], &[0.5, 0.2, 2.0]]);
        let i = a.inverse().unwrap().mul(&a);
        for r in 0..3 {
            for c in 0..3 {
                assert!((i[(r, c)] - if r == c { 1.0 } else { 0.0 }).abs() < 1e-12);
            }
        }
        let (ev, v) = sym_eigen(&a);
        for k in 0..3 {
            let col: Vec<f64> = (0..3).map(|r| v[(r, k)]).collect();
            let av = a.mul_vec(&col);
            for r in 0..3 {
                assert!((av[r] - ev[k] * col[r]).abs() < 1e-9);
            }
        }
        assert!(a.cholesky().is_some());
    }
}
