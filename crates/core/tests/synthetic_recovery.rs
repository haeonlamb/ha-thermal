//! Method validation on synthetic data: simulate a room with known parameters through the full
//! measurement chain (Commax hysteresis on a noisy 1 C reading, 0.1 C ceiling sensor with an
//! offset), fit with the same continuous-discrete Kalman likelihood and check recovery.

use ha_thermal_core::fit::{self, synthetic_room};
use ha_thermal_core::model::{ModelKind, P};
use ha_thermal_core::thermostat::Rule;

#[test]
fn recovers_known_parameters_with_fine_sensor() {
    // 12 days of 5-min data, about the length of one recorder window
    let (d, truth) = synthetic_room(11, 12.0, true);
    let fr = fit::fit_room(&d, ModelKind::R2C2W, Rule::LT_GT, 5, None, 6000, false);
    let rel = |p: P| (fr.params.get(p) - truth.get(p)).abs() / truth.get(p).abs();
    // dynamic parameters that matter for control (weak priors + 1 C quantisation => ~30 %)
    assert!(rel(P::H) < 0.35, "h {} vs {}", fr.params.get(P::H), truth.get(P::H));
    assert!(rel(P::Kfa) < 0.4, "k_fa {} vs {}", fr.params.get(P::Kfa), truth.get(P::Kfa));
    assert!(rel(P::Ko) < 0.5, "k_o {} vs {}", fr.params.get(P::Ko), truth.get(P::Ko));
    assert!((fr.params.get(P::BFine) - truth.get(P::BFine)).abs() < 0.2);
    // derived: time to +1 C after the loop opens within 25 %
    let (_, lag_t, _) = fit::heatup(&truth, 0.0, 0.0);
    let (_, lag_e, _) = fit::heatup(&fr.params, 0.0, 0.0);
    assert!((lag_e - lag_t).abs() / lag_t < 0.25, "lag {lag_e} vs {lag_t}");
}

#[test]
fn recovers_heating_dynamics_from_quantised_reading_only() {
    // a room with only the 1 C thermostat reading (no fine sensor)
    let (d, truth) = synthetic_room(23, 10.0, false);
    let fr = fit::fit_room(&d, ModelKind::R2C2W, Rule::LT_GT, 7, None, 6000, false);
    let (_, lag_t, rate_t) = fit::heatup(&truth, 0.0, 0.0);
    let (_, lag_e, rate_e) = fit::heatup(&fr.params, 0.0, 0.0);
    assert!((lag_e - lag_t).abs() / lag_t < 0.4, "lag {lag_e} vs {lag_t}");
    assert!((rate_e - rate_t).abs() / rate_t < 0.4, "rate {rate_e} vs {rate_t}");
}

#[test]
fn interval_censored_likelihood_prefers_truth_over_wrong_offsets() {
    let (d, truth) = synthetic_room(3, 4.0, true);
    let (nll_true, _) = fit::negloglik(&truth, &d, None);
    let mut wrong = truth.clone();
    wrong.set(P::BFine, truth.get(P::BFine) + 0.8);
    let (nll_wrong, _) = fit::negloglik(&wrong, &d, None);
    assert!(nll_true < nll_wrong);
}
