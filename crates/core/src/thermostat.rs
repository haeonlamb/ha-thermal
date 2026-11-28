//! Emulation of the Commax heating controller's on/off hysteresis.
//!
//! The controller only knows its own 1 C BCD room reading `y` and the setpoint `sp`. A rule
//! (on_below, off_at) means: open the loop when `y <= sp - on_below`, close it when
//! `y >= sp + off_at`, otherwise keep the previous state. Mode off -> closed. Away is just
//! setpoint 10 (frost protection) and follows the same rule.

use crate::extract::{MODE_AWAY, MODE_HEAT};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct Rule {
    pub on_below: i32,
    pub off_at: i32,
}

impl Rule {
    pub const LT_GE: Rule = Rule { on_below: 1, off_at: 0 };
    pub const LT_GT: Rule = Rule { on_below: 1, off_at: 1 };
    pub const LE_GT: Rule = Rule { on_below: 0, off_at: 1 };
    pub const LT1_GE: Rule = Rule { on_below: 2, off_at: 0 };
    pub const LT1_GT: Rule = Rule { on_below: 2, off_at: 1 };

    pub fn candidates() -> Vec<Rule> {
        vec![Rule::LT_GE, Rule::LT_GT, Rule::LE_GT, Rule::LT1_GE, Rule::LT1_GT]
    }

    pub fn name(&self) -> String {
        let on = match self.on_below {
            0 => "y<=sp".to_string(),
            1 => "y<sp".to_string(),
            k => format!("y<=sp-{k}"),
        };
        let off = match self.off_at {
            0 => "y>=sp".to_string(),
            1 => "y>sp".to_string(),
            k => format!("y>=sp+{k}"),
        };
        format!("on:{on} off:{off}")
    }

    /// Width of the implied deadband on the integer reading (degrees between the on and off thresholds).
    pub fn deadband_steps(&self) -> i32 {
        self.on_below + self.off_at - 1
    }

    #[inline]
    pub fn step(&self, prev_on: bool, y: f64, sp: f64) -> bool {
        if !y.is_finite() || !sp.is_finite() {
            return prev_on;
        }
        let yi = y.round() as i32;
        let si = sp.round() as i32;
        if yi <= si - self.on_below {
            true
        } else if yi >= si + self.off_at {
            false
        } else {
            prev_on
        }
    }
}

/// Emulate the loop state on a regular grid from observed reading, setpoint and mode.
pub fn emulate(rule: Rule, y: &[f64], sp: &[f64], mode: &[f64]) -> Vec<f64> {
    let mut u = vec![0.0; y.len()];
    let mut on = false;
    for i in 0..y.len() {
        let m = mode[i];
        if m == MODE_HEAT || m == MODE_AWAY {
            on = rule.step(on, y[i], sp[i]);
        } else if m.is_finite() {
            on = false;
        }
        u[i] = if on { 1.0 } else { 0.0 };
    }
    u
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hysteresis_rules() {
        let r = Rule::LT_GT;
        assert!(r.step(false, 19.0, 20.0));
        assert!(r.step(true, 20.0, 20.0));
        assert!(!r.step(false, 20.0, 20.0));
        assert!(!r.step(true, 21.0, 20.0));
        let r0 = Rule::LT_GE;
        assert!(!r0.step(true, 20.0, 20.0));
        let y = [19.0, 20.0, 21.0, 20.0];
        let sp = [20.0; 4];
        let m = [1.0; 4];
        assert_eq!(emulate(Rule::LT_GT, &y, &sp, &m), vec![1.0, 1.0, 0.0, 0.0]);
    }
}
