//! Residential progressive electricity tariff (KEPCO 주택용 저압 by default).
//!
//! Defaults follow KEPCO's tariff table (전기공급약관 별표1, checked 2026-11-28): base 910/1,600/7,300
//! KRW, energy 120.0/214.6/307.3 KRW/kWh in blocks of 200/400 kWh (summer Jul–Aug 300/450),
//! climate-environment 9.0 and fuel-cost adjustment +5.0 KRW/kWh, VAT 10 % (round half up),
//! power-industry fund 2.7 % (truncate to 10 KRW), bill truncated to 10 KRW, super-user rate
//! 736.2 KRW/kWh above 1,000 kWh in Jul–Aug and Dec–Feb, minimum charge 1,000 KRW.
//! Every number is configurable; the bill reproduces the published examples (see tests).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tier {
    /// upper bound of the block in kWh (None = open)
    pub to_kwh: Option<f64>,
    pub base_krw: f64,
    pub rate_krw_per_kwh: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tariff {
    pub name: String,
    pub other: Vec<Tier>,
    pub summer: Vec<Tier>,
    pub summer_months: Vec<u32>,
    pub climate_krw_per_kwh: f64,
    pub fuel_krw_per_kwh: f64,
    pub vat: f64,
    pub fund: f64,
    pub superuser_months: Vec<u32>,
    pub superuser_threshold_kwh: f64,
    pub superuser_rate: f64,
    pub minimum_krw: f64,
    /// provenance shown in the UI
    pub source: String,
}

impl Default for Tariff {
    fn default() -> Self {
        let t = |to: Option<f64>, b: f64, r: f64| Tier { to_kwh: to, base_krw: b, rate_krw_per_kwh: r };
        Tariff {
            name: "KEPCO 주택용 저압 (누진 3단계)".into(),
            other: vec![t(Some(200.0), 910.0, 120.0), t(Some(400.0), 1600.0, 214.6), t(None, 7300.0, 307.3)],
            summer: vec![t(Some(300.0), 910.0, 120.0), t(Some(450.0), 1600.0, 214.6), t(None, 7300.0, 307.3)],
            summer_months: vec![7, 8],
            climate_krw_per_kwh: 9.0,
            fuel_krw_per_kwh: 5.0,
            vat: 0.10,
            fund: 0.027,
            superuser_months: vec![12, 1, 2, 7, 8],
            superuser_threshold_kwh: 1000.0,
            superuser_rate: 736.2,
            minimum_krw: 1000.0,
            source: "한국전력 전기요금표 · 전기공급약관 별표1 (2023-05-16 요율, 2026년 4분기까지 유지). 연료비조정요금 +5.0원/kWh(2026년 4분기), 전력산업기반기금 2.7%(2025-07-01부터)"
                .into(),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Bill {
    pub kwh: f64,
    pub tier: usize,
    pub subtotal: f64,
    pub total: f64,
}

impl Tariff {
    /// 주택용 고압 (apartment 단일계약 billing): 730/1,260/6,060 KRW, 105.0/174.0/242.3 KRW/kWh,
    /// super-user 601.3 KRW/kWh (별표1; the tariff page still shows 593.3 - unverified).
    pub fn high_voltage() -> Tariff {
        let t = |to: Option<f64>, b: f64, r: f64| Tier { to_kwh: to, base_krw: b, rate_krw_per_kwh: r };
        Tariff {
            name: "KEPCO 주택용 고압 (누진 3단계)".into(),
            other: vec![t(Some(200.0), 730.0, 105.0), t(Some(400.0), 1260.0, 174.0), t(None, 6060.0, 242.3)],
            summer: vec![t(Some(300.0), 730.0, 105.0), t(Some(450.0), 1260.0, 174.0), t(None, 6060.0, 242.3)],
            superuser_rate: 601.3,
            minimum_krw: 0.0,
            ..Tariff::default()
        }
    }

    /// Editable parameters with Korean labels (rendered by the service's settings view).
    pub fn editable_json(&self) -> serde_json::Value {
        let tiers = |v: &[Tier]| -> serde_json::Value {
            v.iter()
                .enumerate()
                .map(|(i, t)| serde_json::json!({"tier": i + 1, "to_kwh": t.to_kwh, "base_krw": t.base_krw, "rate_krw_per_kwh": t.rate_krw_per_kwh}))
                .collect()
        };
        serde_json::json!({
            "values": self,
            "labels": {
                "name": "요금제",
                "other": "기타 계절 누진 구간 (상한 kWh · 기본요금 원 · 전력량요금 원/kWh)",
                "summer": "하계(7–8월) 누진 구간",
                "summer_months": "하계 월",
                "climate_krw_per_kwh": "기후환경요금 (원/kWh)",
                "fuel_krw_per_kwh": "연료비조정요금 (원/kWh, 분기마다 변경)",
                "vat": "부가가치세율",
                "fund": "전력산업기반기금 요율 (2025-07-01부터 2.7%)",
                "superuser_months": "슈퍼유저 적용 월",
                "superuser_threshold_kwh": "슈퍼유저 기준 (kWh)",
                "superuser_rate": "슈퍼유저 요금 (원/kWh)",
                "minimum_krw": "최저요금 (원)",
                "voltage": "공급 방식: 저압(종합/호별계약) 또는 고압(단일계약) — 관리비 고지서로 확인",
            },
            "presets": {"low_voltage": Tariff::default().name, "high_voltage": Tariff::high_voltage().name},
            "tiers_other": tiers(&self.other),
            "tiers_summer": tiers(&self.summer),
            "marginal_now_hint": {
                "tier1": self.marginal(100.0, 7).round(),
                "tier2": self.marginal(350.0, 7).round(),
                "tier3": self.marginal(500.0, 7).round(),
            },
            "source": self.source,
            "unverified": ["검침 기간이 7/1·9/1에 걸칠 때 일할 계산 방식", "2027년 1분기 연료비조정단가", "저압/고압(단일계약) 여부와 관리사무소 배분 방식"],
        })
    }

    /// Flat editable parameters (keys used by the settings UI) plus the extra cooling-cost inputs.
    pub fn to_flat(&self, standby_w: f64, untracked_kwh_month: f64) -> serde_json::Value {
        let g = |v: &[Tier], i: usize| v.get(i).cloned().unwrap_or(Tier { to_kwh: None, base_krw: 0.0, rate_krw_per_kwh: 0.0 });
        serde_json::json!({
            "name": self.name,
            "tier1_kwh": g(&self.other, 0).to_kwh, "tier2_kwh": g(&self.other, 1).to_kwh,
            "summer_tier1_kwh": g(&self.summer, 0).to_kwh, "summer_tier2_kwh": g(&self.summer, 1).to_kwh,
            "base_low": g(&self.other, 0).base_krw, "base_mid": g(&self.other, 1).base_krw, "base_high": g(&self.other, 2).base_krw,
            "rate_low": g(&self.other, 0).rate_krw_per_kwh, "rate_mid": g(&self.other, 1).rate_krw_per_kwh, "rate_high": g(&self.other, 2).rate_krw_per_kwh,
            "climate_rate": self.climate_krw_per_kwh, "fuel_adj_rate": self.fuel_krw_per_kwh,
            "vat": self.vat, "fund": self.fund,
            "superuser_kwh": self.superuser_threshold_kwh, "superuser_rate": self.superuser_rate,
            "summer_months": self.summer_months,
            "standby_w": standby_w, "untracked_kwh_month": untracked_kwh_month,
        })
    }

    /// Inverse of `to_flat` (missing keys keep this tariff's values).
    pub fn with_flat(&self, v: &serde_json::Value) -> Tariff {
        let mut t = self.clone();
        let f = |k: &str| v.get(k).and_then(|x| x.as_f64());
        if let Some(n) = v.get("name").and_then(|x| x.as_str()) {
            t.name = n.to_string();
        }
        let set_tiers = |tiers: &mut Vec<Tier>, b1: Option<f64>, b2: Option<f64>| {
            if let Some(x) = b1 {
                tiers[0].to_kwh = Some(x)
            }
            if let Some(x) = b2 {
                tiers[1].to_kwh = Some(x)
            }
        };
        set_tiers(&mut t.other, f("tier1_kwh"), f("tier2_kwh"));
        set_tiers(&mut t.summer, f("summer_tier1_kwh"), f("summer_tier2_kwh"));
        for tiers in [&mut t.other, &mut t.summer] {
            for (i, (bk, rk)) in [("base_low", "rate_low"), ("base_mid", "rate_mid"), ("base_high", "rate_high")].iter().enumerate() {
                if let Some(x) = f(bk) {
                    tiers[i].base_krw = x
                }
                if let Some(x) = f(rk) {
                    tiers[i].rate_krw_per_kwh = x
                }
            }
        }
        if let Some(x) = f("climate_rate") {
            t.climate_krw_per_kwh = x
        }
        if let Some(x) = f("fuel_adj_rate") {
            t.fuel_krw_per_kwh = x
        }
        if let Some(x) = f("vat") {
            t.vat = x
        }
        if let Some(x) = f("fund") {
            t.fund = x
        }
        if let Some(x) = f("superuser_kwh") {
            t.superuser_threshold_kwh = x
        }
        if let Some(x) = f("superuser_rate") {
            t.superuser_rate = x
        }
        t
    }

    pub fn tiers(&self, month: u32) -> &[Tier] {
        if self.summer_months.contains(&month) { &self.summer } else { &self.other }
    }

    /// Monthly bill in KRW (rounded like the published examples) for a monthly total.
    pub fn bill(&self, kwh_f: f64, month: u32) -> Bill {
        let kwh = kwh_f.max(0.0).round();
        let tiers = self.tiers(month);
        let mut energy = 0.0;
        let mut lo = 0.0;
        let mut tier = 1;
        let mut base = tiers.first().map(|t| t.base_krw).unwrap_or(0.0);
        let su = self.superuser_months.contains(&month);
        for (i, t) in tiers.iter().enumerate() {
            let hi = t.to_kwh.unwrap_or(f64::INFINITY);
            if kwh > lo {
                let mut q = kwh.min(hi) - lo;
                if su && t.to_kwh.is_none() && kwh > self.superuser_threshold_kwh {
                    let excess = kwh - self.superuser_threshold_kwh.max(lo);
                    q -= excess;
                    energy += excess * self.superuser_rate;
                }
                energy += q * t.rate_krw_per_kwh;
                tier = i + 1;
                base = t.base_krw;
            }
            lo = hi;
        }
        let energy = (energy + 1e-9).floor();
        let climate = (kwh * self.climate_krw_per_kwh + 1e-9).floor();
        let fuel = (kwh * self.fuel_krw_per_kwh + 1e-9).floor();
        let subtotal = (base + energy + climate + fuel).max(self.minimum_krw);
        let vat = (subtotal * self.vat + 0.5).floor();
        let fund = (subtotal * self.fund / 10.0 + 1e-9).floor() * 10.0;
        let total = ((subtotal + vat + fund) / 10.0).floor() * 10.0;
        Bill { kwh, tier, subtotal, total }
    }

    /// Smooth cost of a monthly total (no rounding) - used for marginal costs and savings so that
    /// a few kWh do not vanish in the 10-KRW truncation.
    pub fn cost_smooth(&self, kwh: f64, month: u32) -> f64 {
        let kwh = kwh.max(0.0);
        let tiers = self.tiers(month);
        let mut energy = 0.0;
        let mut lo = 0.0;
        let mut base = tiers.first().map(|t| t.base_krw).unwrap_or(0.0);
        let su = self.superuser_months.contains(&month);
        for t in tiers {
            let hi = t.to_kwh.unwrap_or(f64::INFINITY);
            if kwh > lo {
                let mut q = kwh.min(hi) - lo;
                if su && t.to_kwh.is_none() && kwh > self.superuser_threshold_kwh {
                    let excess = kwh - self.superuser_threshold_kwh.max(lo);
                    q -= excess;
                    energy += excess * self.superuser_rate;
                }
                energy += q * t.rate_krw_per_kwh;
                base = t.base_krw;
            }
            lo = hi;
        }
        let sub = (base + energy + kwh * (self.climate_krw_per_kwh + self.fuel_krw_per_kwh)).max(self.minimum_krw);
        sub * (1.0 + self.vat + self.fund)
    }

    /// Marginal price of one more kWh at a monthly total (KRW/kWh incl. surcharges and taxes).
    pub fn marginal(&self, kwh: f64, month: u32) -> f64 {
        self.cost_smooth(kwh + 1.0, month) - self.cost_smooth(kwh, month)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reproduces_published_bills() {
        let t = Tariff::default();
        // KEPCO bill calculator examples (fund 2.7 %)
        assert_eq!(t.bill(450.0, 7).total, 85740.0);
        assert_eq!(t.bill(451.0, 7).total, 92530.0);
        assert_eq!(t.bill(419.0, 8).total, 77760.0);
        assert_eq!(t.bill(484.0, 8).total, 104480.0);
        assert_eq!(t.bill(350.0, 11).total, 70640.0);
        // KEPCO PDF example with the old 3.7 % fund
        let old = Tariff { fund: 0.037, ..Default::default() };
        assert_eq!(old.bill(450.0, 11).total, 109010.0);
        // the minimum charge applies to tiny months
        assert!(t.bill(0.0, 5).subtotal >= 1000.0);
        // flat round trip (settings UI)
        let flat = t.to_flat(15.0, 150.0);
        assert_eq!(flat["rate_mid"], 214.6);
        let mut f2 = flat.clone();
        f2["fund"] = serde_json::json!(0.037);
        assert_eq!(t.with_flat(&f2).bill(450.0, 11).total, 109010.0);
        // high-voltage preset is cheaper per kWh
        let hv = Tariff::high_voltage();
        assert!(hv.bill(450.0, 7).total < t.bill(450.0, 7).total);
    }

    #[test]
    fn marginal_prices_follow_tiers() {
        let t = Tariff::default();
        assert!((t.marginal(100.0, 7) - 151.0).abs() < 1.0);
        assert!((t.marginal(350.0, 7) - 257.6).abs() < 1.0);
        assert!((t.marginal(500.0, 7) - 362.1).abs() < 1.0);
        // crossing 450 kWh in summer adds the base-charge step (~6,424 KRW incl. tax)
        let jump = t.cost_smooth(450.5, 7) - t.cost_smooth(449.5, 7);
        assert!(jump > 6000.0, "{jump}");
        // super-user above 1,000 kWh in August
        assert!((t.marginal(1100.0, 8) - 845.5).abs() < 1.0);
    }
}
