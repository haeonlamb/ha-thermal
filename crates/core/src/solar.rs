//! NOAA solar position algorithm (the "General Solar Position Calculations" spreadsheet
//! formulation, Meeus-based) plus clear-sky irradiance and a cloud-cover proxy.

use std::f64::consts::PI;

fn rad(d: f64) -> f64 {
    d * PI / 180.0
}
fn deg(r: f64) -> f64 {
    r * 180.0 / PI
}

#[derive(Debug, Clone, Copy)]
pub struct SolarPos {
    /// Apparent elevation above the horizon incl. atmospheric refraction (degrees).
    pub elevation: f64,
    /// Azimuth clockwise from north (degrees).
    pub azimuth: f64,
    pub declination: f64,
    /// Equation of time (minutes).
    pub eq_time_min: f64,
}

/// Solar position for a unix timestamp at latitude/longitude (degrees, east positive).
pub fn solar_position(ts: i64, lat: f64, lon: f64) -> SolarPos {
    let jd = ts as f64 / 86_400.0 + 2_440_587.5;
    let jc = (jd - 2_451_545.0) / 36_525.0;
    let geom_mean_long = (280.46646 + jc * (36_000.769_83 + jc * 0.0003032)).rem_euclid(360.0);
    let geom_mean_anom = 357.52911 + jc * (35_999.050_29 - 0.0001537 * jc);
    let ecc = 0.016708634 - jc * (0.000042037 + 0.0000001267 * jc);
    let m = rad(geom_mean_anom);
    let eq_ctr = m.sin() * (1.914602 - jc * (0.004817 + 0.000014 * jc)) + (2.0 * m).sin() * (0.019993 - 0.000101 * jc) + (3.0 * m).sin() * 0.000289;
    let true_long = geom_mean_long + eq_ctr;
    let omega = 125.04 - 1934.136 * jc;
    let app_long = true_long - 0.00569 - 0.00478 * rad(omega).sin();
    let mean_obliq = 23.0 + (26.0 + (21.448 - jc * (46.815 + jc * (0.00059 - jc * 0.001813))) / 60.0) / 60.0;
    let obliq_corr = mean_obliq + 0.00256 * rad(omega).cos();
    let decl = deg((rad(obliq_corr).sin() * rad(app_long).sin()).asin());
    let y = (rad(obliq_corr / 2.0)).tan().powi(2);
    let l0 = rad(geom_mean_long);
    let eq_time = 4.0
        * deg(y * (2.0 * l0).sin() - 2.0 * ecc * m.sin() + 4.0 * ecc * y * m.sin() * (2.0 * l0).cos()
            - 0.5 * y * y * (4.0 * l0).sin()
            - 1.25 * ecc * ecc * (2.0 * m).sin());
    // true solar time in minutes (UTC based, timezone 0)
    let minutes_utc = (ts.rem_euclid(86_400)) as f64 / 60.0;
    let tst = (minutes_utc + eq_time + 4.0 * lon).rem_euclid(1440.0);
    let ha = if tst / 4.0 < 0.0 { tst / 4.0 + 180.0 } else { tst / 4.0 - 180.0 };
    let latr = rad(lat);
    let declr = rad(decl);
    let cos_zen = latr.sin() * declr.sin() + latr.cos() * declr.cos() * rad(ha).cos();
    let zen = deg(cos_zen.clamp(-1.0, 1.0).acos());
    let elev = 90.0 - zen;
    // refraction (NOAA)
    let refr = if elev > 85.0 {
        0.0
    } else if elev > 5.0 {
        let te = rad(elev).tan();
        (58.1 / te - 0.07 / te.powi(3) + 0.000086 / te.powi(5)) / 3600.0
    } else if elev > -0.575 {
        (1735.0 + elev * (-518.2 + elev * (103.4 + elev * (-12.79 + elev * 0.711)))) / 3600.0
    } else {
        (-20.772 / rad(elev).tan()) / 3600.0
    };
    let az = {
        let zr = rad(zen);
        let num = latr.sin() * zr.cos() - declr.sin();
        let den = latr.cos() * zr.sin();
        let a = if den.abs() < 1e-12 { 0.0 } else { deg((num / den).clamp(-1.0, 1.0).acos()) };
        if ha > 0.0 { (a + 180.0).rem_euclid(360.0) } else { (540.0 - a).rem_euclid(360.0) }
    };
    SolarPos { elevation: elev + refr, azimuth: az, declination: decl, eq_time_min: eq_time }
}

/// Haurwitz clear-sky global horizontal irradiance (W/m^2) from elevation (degrees).
pub fn clear_sky_ghi(elevation_deg: f64) -> f64 {
    if elevation_deg <= 0.0 {
        return 0.0;
    }
    let cz = rad(elevation_deg).sin();
    1098.0 * cz * (-0.057 / cz).exp()
}

/// Kasten-Czeplak cloud attenuation: GHI = GHI_cs (1 - 0.75 (N)^3.4), N in [0,1].
pub fn cloud_attenuated_ghi(elevation_deg: f64, cloud_pct: f64) -> f64 {
    let n = (cloud_pct / 100.0).clamp(0.0, 1.0);
    clear_sky_ghi(elevation_deg) * (1.0 - 0.75 * n.powf(3.4))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::parse_kst;

    #[test]
    fn noon_elevation_mid_latitude_winter() {
        // Near solar noon on the winter solstice at 37.5N, 127.0E: elevation ~ 90 - 37.5 - 23.44.
        let lat = 37.5;
        let lon = 127.0;
        let mut best = -90.0f64;
        let t0 = parse_kst("2026-12-21 11:00").unwrap();
        for k in 0..180 {
            let p = solar_position(t0 + k * 60, lat, lon);
            best = best.max(p.elevation);
        }
        assert!((best - 29.1).abs() < 0.5, "max elevation {best}");
        // Midnight: below horizon
        let p = solar_position(parse_kst("2026-12-21 00:00").unwrap(), lat, lon);
        assert!(p.elevation < -50.0);
        // Equinox noon elevation ~ 90 - 37.5
        let t1 = parse_kst("2026-03-20 11:30").unwrap();
        let mut b2 = -90.0f64;
        for k in 0..120 {
            b2 = b2.max(solar_position(t1 + k * 60, lat, lon).elevation);
        }
        assert!((b2 - 52.5).abs() < 0.7, "{b2}");
        assert!(clear_sky_ghi(30.0) > 400.0 && clear_sky_ghi(30.0) < 600.0);
        assert!(cloud_attenuated_ghi(30.0, 100.0) < 0.3 * clear_sky_ghi(30.0));
    }
}
