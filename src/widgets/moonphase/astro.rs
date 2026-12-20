// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 ntrospect0

//! Lunar phase arithmetic, after Jean Meeus, *Astronomical Algorithms*
//! (2nd ed.): chapter 49 for the instants of the principal phases and
//! chapter 48 for the illuminated fraction. Runs offline.

use chrono::{DateTime, TimeZone, Utc};

/// TT − UT in seconds. It drifts by well under a second a year.
const DELTA_T_SECS: f64 = 69.0;
const J2000: f64 = 2_451_545.0;
const UNIX_EPOCH_JD: f64 = 2_440_587.5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrincipalPhase {
    New,
    FirstQuarter,
    Full,
    ThirdQuarter,
}

impl PrincipalPhase {
    pub fn name(self) -> &'static str {
        match self {
            Self::New => "New Moon",
            Self::FirstQuarter => "First Quarter",
            Self::Full => "Full Moon",
            Self::ThirdQuarter => "Third Quarter",
        }
    }

    fn from_quarter(q: i64) -> Self {
        match q.rem_euclid(4) {
            0 => Self::New,
            1 => Self::FirstQuarter,
            2 => Self::Full,
            _ => Self::ThirdQuarter,
        }
    }

    /// Whether the moon is growing in the stretch leading up to this phase.
    pub fn ends_waxing_stretch(self) -> bool {
        matches!(self, Self::FirstQuarter | Self::Full)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PhaseEvent {
    pub phase: PrincipalPhase,
    pub at: DateTime<Utc>,
}

fn sin_deg(a: f64) -> f64 {
    a.to_radians().sin()
}

fn cos_deg(a: f64) -> f64 {
    a.to_radians().cos()
}

/// Instant of the `quarter`-th principal phase counted from the new moon
/// of 6 January 2000.
fn phase_instant(quarter: i64) -> DateTime<Utc> {
    let k = quarter as f64 / 4.0;
    let t = k / 1236.85;
    let mean = 2_451_550.097_66 + 29.530_588_861 * k + 0.000_154_37 * t * t
        - 0.000_000_150 * t.powi(3)
        + 0.000_000_000_73 * t.powi(4);
    let e = 1.0 - 0.002_516 * t - 0.000_007_4 * t * t;
    // Sun's anomaly, moon's anomaly, moon's argument of latitude, node.
    let m = 2.5534 + 29.105_356_70 * k - 0.000_001_4 * t * t - 0.000_000_11 * t.powi(3);
    let p = 201.5643 + 385.816_935_28 * k + 0.010_758_2 * t * t + 0.000_012_38 * t.powi(3)
        - 0.000_000_058 * t.powi(4);
    let f = 160.7108 + 390.670_502_84 * k - 0.001_611_8 * t * t - 0.000_002_27 * t.powi(3)
        + 0.000_000_011 * t.powi(4);
    let o = 124.7746 - 1.563_755_88 * k + 0.002_067_2 * t * t + 0.000_002_15 * t.powi(3);
    let s = sin_deg;
    let phase = PrincipalPhase::from_quarter(quarter);

    let mut correction = match phase {
        PrincipalPhase::New | PrincipalPhase::Full => {
            let a = if phase == PrincipalPhase::New {
                [
                    -0.40720, 0.17241, 0.01608, 0.01039, 0.00739, -0.00514, 0.00208,
                ]
            } else {
                [
                    -0.40614, 0.17302, 0.01614, 0.01043, 0.00734, -0.00515, 0.00209,
                ]
            };
            a[0] * s(p)
                + a[1] * e * s(m)
                + a[2] * s(2.0 * p)
                + a[3] * s(2.0 * f)
                + a[4] * e * s(p - m)
                + a[5] * e * s(p + m)
                + a[6] * e * e * s(2.0 * m)
                - 0.00111 * s(p - 2.0 * f)
                - 0.00057 * s(p + 2.0 * f)
                + 0.00056 * e * s(2.0 * p + m)
                - 0.00042 * s(3.0 * p)
                + 0.00042 * e * s(m + 2.0 * f)
                + 0.00038 * e * s(m - 2.0 * f)
                - 0.00024 * e * s(2.0 * p - m)
                - 0.00017 * s(o)
                - 0.00007 * s(p + 2.0 * m)
                + 0.00004 * s(2.0 * p - 2.0 * f)
                + 0.00004 * s(3.0 * m)
                + 0.00003 * s(p + m - 2.0 * f)
                + 0.00003 * s(2.0 * p + 2.0 * f)
                - 0.00003 * s(p + m + 2.0 * f)
                + 0.00003 * s(p - m + 2.0 * f)
                - 0.00002 * s(p - m - 2.0 * f)
                - 0.00002 * s(3.0 * p + m)
                + 0.00002 * s(4.0 * p)
        }
        PrincipalPhase::FirstQuarter | PrincipalPhase::ThirdQuarter => {
            let base = -0.62801 * s(p) + 0.17172 * e * s(m) - 0.01183 * e * s(p + m)
                + 0.00862 * s(2.0 * p)
                + 0.00804 * s(2.0 * f)
                + 0.00454 * e * s(p - m)
                + 0.00204 * e * e * s(2.0 * m)
                - 0.00180 * s(p - 2.0 * f)
                - 0.00070 * s(p + 2.0 * f)
                - 0.00040 * s(3.0 * p)
                - 0.00034 * e * s(2.0 * p - m)
                + 0.00032 * e * s(m + 2.0 * f)
                + 0.00032 * e * s(m - 2.0 * f)
                - 0.00028 * e * e * s(p + 2.0 * m)
                + 0.00027 * e * s(2.0 * p + m)
                - 0.00017 * s(o)
                - 0.00005 * s(p - m - 2.0 * f)
                + 0.00004 * s(2.0 * p + 2.0 * f)
                - 0.00004 * s(p + m + 2.0 * f)
                + 0.00004 * s(p - 2.0 * m)
                + 0.00003 * s(p + m - 2.0 * f)
                + 0.00003 * s(3.0 * m)
                + 0.00002 * s(2.0 * p - 2.0 * f)
                + 0.00002 * s(p - m + 2.0 * f)
                - 0.00002 * s(3.0 * p + m);
            let w = 0.00306 - 0.00038 * e * cos_deg(m) + 0.00026 * cos_deg(p)
                - 0.00002 * cos_deg(p - m)
                + 0.00002 * cos_deg(p + m)
                + 0.00002 * cos_deg(2.0 * f);
            if phase == PrincipalPhase::FirstQuarter {
                base + w
            } else {
                base - w
            }
        }
    };

    // Planetary arguments: (constant, rate per lunation, amplitude × 1e6).
    const PLANETARY: [(f64, f64, f64); 14] = [
        (299.77, 0.107_408, 325.0),
        (251.88, 0.016_321, 165.0),
        (251.83, 26.651_886, 164.0),
        (349.42, 36.412_478, 126.0),
        (84.66, 18.206_239, 110.0),
        (141.74, 53.303_771, 62.0),
        (207.14, 2.453_732, 60.0),
        (154.84, 7.306_860, 56.0),
        (34.52, 27.261_239, 47.0),
        (207.19, 0.121_824, 42.0),
        (291.34, 1.844_379, 40.0),
        (161.72, 24.198_154, 37.0),
        (239.56, 25.513_099, 35.0),
        (331.55, 3.592_518, 23.0),
    ];
    for (i, (constant, rate, amplitude)) in PLANETARY.iter().enumerate() {
        let secular = if i == 0 { 0.009_173 * t * t } else { 0.0 };
        correction += amplitude * 1e-6 * s(constant + rate * k - secular);
    }

    let unix_secs = (mean + correction - UNIX_EPOCH_JD) * 86_400.0 - DELTA_T_SECS;
    Utc.timestamp_opt(unix_secs.round() as i64, 0)
        .single()
        .unwrap_or_default()
}

/// The principal phase immediately before `now`, followed by the next
/// `count` after it.
pub fn around(now: DateTime<Utc>, count: usize) -> (PhaseEvent, Vec<PhaseEvent>) {
    let years = (now.timestamp() - 946_684_800) as f64 / (365.25 * 86_400.0);
    // Start two lunations early so the first candidate is always past.
    let mut quarter = ((years * 12.3685).floor() as i64 - 2) * 4;
    let event = |q: i64| PhaseEvent {
        phase: PrincipalPhase::from_quarter(q),
        at: phase_instant(q),
    };
    while phase_instant(quarter + 1) <= now {
        quarter += 1;
    }
    let upcoming = (1..=count as i64).map(|i| event(quarter + i)).collect();
    (event(quarter), upcoming)
}

/// Fraction of the visible disc that is lit, `0.0..=1.0`.
pub fn illuminated_fraction(at: DateTime<Utc>) -> f64 {
    let jde = (at.timestamp() as f64 + DELTA_T_SECS) / 86_400.0 + UNIX_EPOCH_JD;
    let t = (jde - J2000) / 36_525.0;
    let d = 297.850_192_1 + 445_267.111_403_4 * t - 0.001_881_9 * t * t;
    let m = 357.529_109_2 + 35_999.050_290_9 * t - 0.000_153_6 * t * t;
    let p = 134.963_396_4 + 477_198.867_505_5 * t + 0.008_741_4 * t * t;
    let phase_angle = 180.0 - d - 6.289 * sin_deg(p) + 2.100 * sin_deg(m)
        - 1.274 * sin_deg(2.0 * d - p)
        - 0.658 * sin_deg(2.0 * d)
        - 0.214 * sin_deg(2.0 * p)
        - 0.110 * sin_deg(d);
    (1.0 + cos_deg(phase_angle)) / 2.0
}
