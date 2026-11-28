//! Irregular event series -> regular grid resampling.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct Grid {
    pub t0: i64,
    pub dt: i64,
    pub n: usize,
}

impl Grid {
    pub fn new(t0: i64, t1: i64, dt: i64) -> Grid {
        let t0 = t0.div_euclid(dt) * dt;
        let n = ((t1 - t0) / dt).max(0) as usize + 1;
        Grid { t0, dt, n }
    }
    pub fn t(&self, i: usize) -> i64 {
        self.t0 + i as i64 * self.dt
    }
    pub fn index_of(&self, ts: i64) -> Option<usize> {
        if ts < self.t0 {
            return None;
        }
        let i = ((ts - self.t0) / self.dt) as usize;
        (i < self.n).then_some(i)
    }
    pub fn times(&self) -> Vec<i64> {
        (0..self.n).map(|i| self.t(i)).collect()
    }
}

/// Piecewise-constant series (value valid from t[i] until t[i+1]); NaN marks "unavailable".
#[derive(Debug, Clone, Default)]
pub struct Steps {
    pub t: Vec<f64>,
    pub v: Vec<f64>,
}

impl Steps {
    pub fn push(&mut self, t: f64, v: f64) {
        if let Some(&last) = self.t.last()
            && t < last
        {
            return;
        }
        self.t.push(t);
        self.v.push(v);
    }

    /// Value at time ts (last value with t <= ts), None before the first sample.
    pub fn at(&self, ts: f64) -> Option<f64> {
        let i = self.t.partition_point(|&x| x <= ts);
        if i == 0 { None } else { Some(self.v[i - 1]) }
    }

    /// Sample on the grid. `max_age` (s) turns values older than that into NaN.
    pub fn sample(&self, g: &Grid, max_age: Option<f64>) -> Vec<f64> {
        let mut out = vec![f64::NAN; g.n];
        let mut j = 0usize;
        for (i, o) in out.iter_mut().enumerate() {
            let ts = g.t(i) as f64;
            while j < self.t.len() && self.t[j] <= ts {
                j += 1;
            }
            if j > 0 {
                let age = ts - self.t[j - 1];
                if max_age.is_none_or(|m| age <= m) {
                    *o = self.v[j - 1];
                }
            }
        }
        out
    }

    /// Time-weighted mean over each grid cell [t_i, t_i + dt), NaN-aware.
    pub fn sample_mean(&self, g: &Grid) -> Vec<f64> {
        let mut out = vec![f64::NAN; g.n];
        for (i, o) in out.iter_mut().enumerate() {
            let a = g.t(i) as f64;
            let b = a + g.dt as f64;
            let mut k = self.t.partition_point(|&x| x <= a);
            let mut acc = 0.0;
            let mut w = 0.0;
            let mut cur_t = a;
            let mut cur_v = if k == 0 { f64::NAN } else { self.v[k - 1] };
            while cur_t < b {
                let next = if k < self.t.len() { self.t[k].min(b) } else { b };
                if cur_v.is_finite() && next > cur_t {
                    acc += cur_v * (next - cur_t);
                    w += next - cur_t;
                }
                cur_t = next;
                if k < self.t.len() && self.t[k] <= cur_t {
                    cur_v = self.v[k];
                    k += 1;
                }
                if k >= self.t.len() && cur_t >= b {
                    break;
                }
            }
            if w > 0.0 {
                *o = acc / w;
            }
        }
        out
    }
}

/// Point samples to be linearly interpolated (e.g. hourly weather).
#[derive(Debug, Clone, Default)]
pub struct Points {
    pub t: Vec<f64>,
    pub v: Vec<f64>,
}

impl Points {
    pub fn push(&mut self, t: f64, v: f64) {
        if v.is_finite() {
            if let Some(&last) = self.t.last()
                && t <= last
            {
                return;
            }
            self.t.push(t);
            self.v.push(v);
        }
    }

    pub fn interp(&self, ts: f64, max_gap: f64) -> f64 {
        if self.t.is_empty() {
            return f64::NAN;
        }
        let i = self.t.partition_point(|&x| x <= ts);
        if i == 0 {
            return if self.t[0] - ts <= max_gap / 2.0 { self.v[0] } else { f64::NAN };
        }
        if i == self.t.len() {
            let last = self.t.len() - 1;
            return if ts - self.t[last] <= max_gap / 2.0 { self.v[last] } else { f64::NAN };
        }
        let (t0, t1) = (self.t[i - 1], self.t[i]);
        if t1 - t0 > max_gap {
            return f64::NAN;
        }
        let w = (ts - t0) / (t1 - t0);
        self.v[i - 1] * (1.0 - w) + self.v[i] * w
    }

    pub fn sample(&self, g: &Grid, max_gap: f64) -> Vec<f64> {
        (0..g.n).map(|i| self.interp(g.t(i) as f64, max_gap)).collect()
    }
}

/// Fill NaN runs shorter than `max_len` samples by holding the previous value.
pub fn fill_short_gaps(v: &mut [f64], max_len: usize) {
    let n = v.len();
    let mut i = 0;
    while i < n {
        if v[i].is_nan() {
            let s = i;
            while i < n && v[i].is_nan() {
                i += 1;
            }
            if s > 0 && i - s <= max_len {
                let fillv = v[s - 1];
                for x in v[s..i].iter_mut() {
                    *x = fillv;
                }
            }
        } else {
            i += 1;
        }
    }
}

/// Aggregate a fine-grid vector to blocks of `k` samples by mean (NaN-aware).
pub fn block_mean(v: &[f64], k: usize) -> Vec<f64> {
    v.chunks(k)
        .map(|c| {
            let f: Vec<f64> = c.iter().copied().filter(|x| x.is_finite()).collect();
            if f.is_empty() { f64::NAN } else { f.iter().sum::<f64>() / f.len() as f64 }
        })
        .collect()
}

/// Last finite value of each block of `k` samples.
pub fn block_last(v: &[f64], k: usize) -> Vec<f64> {
    v.chunks(k).map(|c| c.iter().rev().copied().find(|x| x.is_finite()).unwrap_or(f64::NAN)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_sampling() {
        let mut s = Steps::default();
        s.push(0.0, 1.0);
        s.push(90.0, 2.0);
        let g = Grid::new(0, 180, 60);
        assert_eq!(s.sample(&g, None), vec![1.0, 1.0, 2.0, 2.0]);
        let m = s.sample_mean(&g);
        assert!((m[1] - 1.5).abs() < 1e-12);
        let mut p = Points::default();
        p.push(0.0, 0.0);
        p.push(100.0, 10.0);
        assert!((p.interp(50.0, 1000.0) - 5.0).abs() < 1e-12);
        let mut v = vec![1.0, f64::NAN, f64::NAN, 4.0, f64::NAN];
        fill_short_gaps(&mut v, 2);
        assert_eq!(v[1], 1.0);
        assert_eq!(v[4], 4.0);
    }
}
