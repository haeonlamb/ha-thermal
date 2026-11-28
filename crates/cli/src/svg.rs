//! Tiny hand-rolled SVG chart writer (line, step, scatter, bar, histogram) with light/dark
//! friendly colours. No external dependencies.

use std::fmt::Write;

pub const PALETTE: [&str; 8] = ["#2563eb", "#dc2626", "#16a34a", "#9333ea", "#ea580c", "#0891b2", "#4b5563", "#ca8a04"];

#[derive(Clone)]
pub struct Series {
    pub name: String,
    pub x: Vec<f64>,
    pub y: Vec<f64>,
    pub color: String,
    pub kind: Kind,
    pub width: f64,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Line,
    Step,
    Points,
    Bars,
}

pub struct Chart {
    pub title: String,
    pub xlabel: String,
    pub ylabel: String,
    pub w: f64,
    pub h: f64,
    pub series: Vec<Series>,
    pub xlim: Option<(f64, f64)>,
    pub ylim: Option<(f64, f64)>,
    pub x_is_time_kst: bool,
    pub bands: Vec<(f64, f64, String)>,
    pub hlines: Vec<(f64, String)>,
    pub xticks_labels: Option<Vec<(f64, String)>>,
}

impl Chart {
    pub fn new(title: &str, xlabel: &str, ylabel: &str) -> Chart {
        Chart {
            title: title.into(),
            xlabel: xlabel.into(),
            ylabel: ylabel.into(),
            w: 900.0,
            h: 360.0,
            series: vec![],
            xlim: None,
            ylim: None,
            x_is_time_kst: false,
            bands: vec![],
            hlines: vec![],
            xticks_labels: None,
        }
    }

    pub fn add(&mut self, name: &str, x: Vec<f64>, y: Vec<f64>, kind: Kind) -> &mut Self {
        let color = PALETTE[self.series.len() % PALETTE.len()].to_string();
        self.series.push(Series { name: name.into(), x, y, color, kind, width: 1.5 });
        self
    }

    fn range(&self) -> (f64, f64, f64, f64) {
        let mut x0 = f64::INFINITY;
        let mut x1 = f64::NEG_INFINITY;
        let mut y0 = f64::INFINITY;
        let mut y1 = f64::NEG_INFINITY;
        for s in &self.series {
            for (x, y) in s.x.iter().zip(&s.y) {
                if x.is_finite() && y.is_finite() {
                    x0 = x0.min(*x);
                    x1 = x1.max(*x);
                    y0 = y0.min(*y);
                    y1 = y1.max(*y);
                }
            }
        }
        if let Some((a, b)) = self.xlim {
            x0 = a;
            x1 = b;
        }
        if let Some((a, b)) = self.ylim {
            y0 = a;
            y1 = b;
        } else if y0.is_finite() {
            let pad = ((y1 - y0) * 0.06).max(0.1);
            y0 -= pad;
            y1 += pad;
            if self.series.iter().any(|s| s.kind == Kind::Bars) {
                y0 = y0.min(0.0);
            }
        }
        if !x0.is_finite() { (0.0, 1.0, 0.0, 1.0) } else { (x0, if x1 > x0 { x1 } else { x0 + 1.0 }, y0, if y1 > y0 { y1 } else { y0 + 1.0 }) }
    }

    pub fn render(&self) -> String {
        let (x0, x1, y0, y1) = self.range();
        // legend layout (wraps)
        let item_w = |n: &str| 22.0 + 7.0 * n.chars().count() as f64;
        let mut rows = 1usize;
        let mut lxp = 58.0;
        for se in &self.series {
            if lxp + item_w(&se.name) > self.w - 10.0 && lxp > 58.0 {
                rows += 1;
                lxp = 58.0;
            }
            lxp += item_w(&se.name);
        }
        let total_h = self.h + 16.0 * (rows as f64 - 1.0);
        let (ml, mr, mt, mb) = (58.0, 16.0, 34.0, 62.0 + 16.0 * (rows as f64 - 1.0));
        let pw = self.w - ml - mr;
        let ph = total_h - mt - mb;
        let sx = |x: f64| ml + (x - x0) / (x1 - x0) * pw;
        let sy = |y: f64| mt + ph - (y - y0) / (y1 - y0) * ph;
        let mut s = String::new();
        let _ = write!(
            s,
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {w} {h}" width="{w}" height="{h}" font-family="-apple-system, 'Apple SD Gothic Neo', 'Noto Sans KR', Helvetica, Arial, sans-serif" font-size="11">
<style>.bg{{fill:#ffffff}}.ax{{stroke:#9ca3af;stroke-width:1}}.gr{{stroke:#e5e7eb;stroke-width:1}}.tx{{fill:#374151}}.ti{{fill:#111827;font-weight:600;font-size:13px}}
@media (prefers-color-scheme: dark){{.bg{{fill:#111827}}.ax{{stroke:#6b7280}}.gr{{stroke:#1f2937}}.tx{{fill:#d1d5db}}.ti{{fill:#f9fafb}}}}</style>
<rect class="bg" width="100%" height="100%"/>
<text class="ti" x="{ml}" y="20">{title}</text>
"#,
            w = self.w,
            h = total_h,
            title = esc(&self.title)
        );
        for (a, b, c) in &self.bands {
            let (ya, yb) = (sy(*b), sy(*a));
            let _ = writeln!(s, r#"<rect x="{ml}" y="{:.1}" width="{pw:.1}" height="{:.1}" fill="{c}" opacity="0.12"/>"#, ya, (yb - ya).max(0.0));
        }
        // y grid
        let yt = nice_ticks(y0, y1, 6);
        for t in &yt {
            let y = sy(*t);
            let _ = writeln!(
                s,
                r#"<line class="gr" x1="{ml}" x2="{:.1}" y1="{y:.1}" y2="{y:.1}"/><text class="tx" x="{:.1}" y="{:.1}" text-anchor="end">{}</text>"#,
                ml + pw,
                ml - 6.0,
                y + 4.0,
                fmt_tick(*t)
            );
        }
        // x ticks
        let xt: Vec<(f64, String)> = if let Some(l) = &self.xticks_labels {
            l.clone()
        } else if self.x_is_time_kst {
            let mut v = Vec::new();
            let d0 = ha_thermal_sim::time::kst_day_index(x0 as i64);
            let d1 = ha_thermal_sim::time::kst_day_index(x1 as i64) + 1;
            let step = ((d1 - d0) / 12).max(1);
            let mut d = d0;
            while d <= d1 {
                let t = ha_thermal_sim::time::kst_midnight_of_day(d) as f64;
                if t >= x0 && t <= x1 {
                    let c = ha_thermal_sim::time::kst_civil(t as i64);
                    v.push((t, format!("{}/{}", c.month, c.day)));
                }
                d += step;
            }
            v
        } else {
            nice_ticks(x0, x1, 8).into_iter().map(|t| (t, fmt_tick(t))).collect()
        };
        for (t, l) in &xt {
            let x = sx(*t);
            let _ = writeln!(
                s,
                r#"<line class="gr" x1="{x:.1}" x2="{x:.1}" y1="{mt}" y2="{:.1}"/><text class="tx" x="{x:.1}" y="{:.1}" text-anchor="middle">{}</text>"#,
                mt + ph,
                mt + ph + 15.0,
                esc(l)
            );
        }
        let _ = writeln!(
            s,
            r#"<line class="ax" x1="{ml}" x2="{ml}" y1="{mt}" y2="{:.1}"/><line class="ax" x1="{ml}" x2="{:.1}" y1="{:.1}" y2="{:.1}"/>"#,
            mt + ph,
            ml + pw,
            mt + ph,
            mt + ph
        );
        for (v, c) in &self.hlines {
            let y = sy(*v);
            let _ = writeln!(s, r#"<line x1="{ml}" x2="{:.1}" y1="{y:.1}" y2="{y:.1}" stroke="{c}" stroke-dasharray="4 3"/>"#, ml + pw);
        }
        let nb = self.series.iter().filter(|s| s.kind == Kind::Bars).count().max(1);
        let mut bi = 0;
        for se in &self.series {
            match se.kind {
                Kind::Line | Kind::Step => {
                    let mut seg = String::new();
                    let mut prev: Option<(f64, f64)> = None;
                    for (x, y) in se.x.iter().zip(&se.y) {
                        if !(x.is_finite() && y.is_finite()) || *x < x0 || *x > x1 {
                            if !seg.is_empty() {
                                let _ = writeln!(s, r#"<polyline fill="none" stroke="{}" stroke-width="{}" points="{}"/>"#, se.color, se.width, seg.trim());
                                seg.clear();
                            }
                            prev = None;
                            continue;
                        }
                        let (px, py) = (sx(*x), sy(*y));
                        if se.kind == Kind::Step
                            && let Some((_, ppy)) = prev
                        {
                            let _ = write!(seg, "{px:.1},{ppy:.1} ");
                        }
                        let _ = write!(seg, "{px:.1},{py:.1} ");
                        prev = Some((px, py));
                    }
                    if !seg.is_empty() {
                        let _ = writeln!(s, r#"<polyline fill="none" stroke="{}" stroke-width="{}" points="{}"/>"#, se.color, se.width, seg.trim());
                    }
                }
                Kind::Points => {
                    for (x, y) in se.x.iter().zip(&se.y) {
                        if x.is_finite() && y.is_finite() {
                            let _ = writeln!(s, r#"<circle cx="{:.1}" cy="{:.1}" r="3" fill="{}" opacity="0.75"/>"#, sx(*x), sy(*y), se.color);
                        }
                    }
                }
                Kind::Bars => {
                    let n = se.x.len().max(1) as f64;
                    let slot = pw / n.max(1.0);
                    let bw = slot * 0.8 / nb as f64;
                    for (x, y) in se.x.iter().zip(&se.y) {
                        if !y.is_finite() {
                            continue;
                        }
                        let cx = sx(*x) - slot * 0.4 + bi as f64 * bw;
                        let (ya, yb) = (sy(y.max(0.0)), sy(y.min(0.0)));
                        let _ = writeln!(s, r#"<rect x="{cx:.1}" y="{ya:.1}" width="{bw:.1}" height="{:.1}" fill="{}"/>"#, (yb - ya).max(0.5), se.color);
                    }
                    bi += 1;
                }
            }
        }
        // legend
        let mut lx = ml;
        let mut ly = total_h - 14.0 - 16.0 * (rows as f64 - 1.0);
        for se in &self.series {
            if lx + item_w(&se.name) > self.w - 10.0 && lx > ml {
                lx = ml;
                ly += 16.0;
            }
            let _ = writeln!(
                s,
                r#"<rect x="{lx:.1}" y="{:.1}" width="10" height="10" fill="{}"/><text class="tx" x="{:.1}" y="{:.1}">{}</text>"#,
                ly - 9.0,
                se.color,
                lx + 14.0,
                ly,
                esc(&se.name)
            );
            lx += item_w(&se.name);
        }
        let _ = writeln!(s, r#"<text class="tx" x="{:.1}" y="{:.1}" text-anchor="middle">{}</text>"#, ml + pw / 2.0, mt + ph + 30.0, esc(&self.xlabel));
        let _ = total_h;
        let _ = writeln!(s, r#"<text class="tx" transform="translate(14,{:.1}) rotate(-90)" text-anchor="middle">{}</text>"#, mt + ph / 2.0, esc(&self.ylabel));
        s.push_str("</svg>\n");
        s
    }
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn fmt_tick(t: f64) -> String {
    if (t - t.round()).abs() < 1e-9 {
        format!("{}", t.round() as i64)
    } else if t.abs() < 10.0 {
        format!("{t:.1}")
    } else {
        format!("{t:.0}")
    }
}

pub fn nice_ticks(a: f64, b: f64, n: usize) -> Vec<f64> {
    if !(a.is_finite() && b.is_finite()) || b <= a {
        return vec![];
    }
    let raw = (b - a) / n as f64;
    let mag = 10f64.powf(raw.log10().floor());
    let step = [1.0, 2.0, 2.5, 5.0, 10.0].iter().map(|m| m * mag).find(|s| *s >= raw).unwrap_or(10.0 * mag);
    let mut t = (a / step).ceil() * step;
    let mut v = Vec::new();
    while t <= b + 1e-9 {
        v.push((t * 1e9).round() / 1e9);
        t += step;
    }
    v
}

/// Histogram helper: returns (bin centres, counts).
pub fn histogram(v: &[f64], lo: f64, hi: f64, nb: usize) -> (Vec<f64>, Vec<f64>) {
    let w = (hi - lo) / nb as f64;
    let mut c = vec![0.0; nb];
    for x in v.iter().filter(|x| x.is_finite()) {
        let i = ((x - lo) / w).floor();
        if i >= 0.0 && (i as usize) < nb {
            c[i as usize] += 1.0;
        }
    }
    ((0..nb).map(|i| lo + (i as f64 + 0.5) * w).collect(), c)
}
