// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 ntrospect0

use chrono::TimeZone;
use ratatui::{backend::TestBackend, Terminal};

use super::*;
use crate::widgets::test_support::buffer_text;

fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
}

fn widget(toml_text: &str) -> MoonPhaseWidget {
    let config: MoonPhaseConfig = toml::from_str(toml_text).expect("valid config");
    MoonPhaseWidget::with_config("main".into(), config, Arc::new(Theme::builtin_defaults()))
}

const UTC_HOME: &str = "label = \"Testville\"\nlatitude = 49.0\nlongitude = 0.0\n\
                        timezone = \"UTC\"\n";

/// Reference instants: US Naval Observatory, rounded there to the minute.
#[test]
fn phase_instants_match_usno() {
    let expected = [
        (PrincipalPhase::Full, utc(2026, 12, 24, 1, 28)),
        (PrincipalPhase::ThirdQuarter, utc(2026, 12, 30, 18, 59)),
    ];
    let (previous, upcoming) = astro::around(utc(2026, 12, 19, 0, 0), 2);
    assert_eq!(previous.phase, PrincipalPhase::FirstQuarter);
    assert!((previous.at - utc(2026, 12, 17, 5, 42)).num_seconds().abs() < 90);
    for (event, (phase, at)) in upcoming.iter().zip(expected) {
        assert_eq!(event.phase, phase);
        assert!((event.at - at).num_seconds().abs() < 90, "{event:?}");
    }
}

#[test]
fn upcoming_rolls_over_once_a_phase_passes() {
    let (_, before) = astro::around(utc(2026, 12, 24, 1, 0), 1);
    let (previous, after) = astro::around(utc(2026, 12, 24, 2, 0), 1);
    assert_eq!(before[0].phase, PrincipalPhase::Full);
    assert_eq!(previous.phase, PrincipalPhase::Full);
    assert_eq!(after[0].phase, PrincipalPhase::ThirdQuarter);
}

#[test]
fn illumination_at_principal_phases() {
    assert!(astro::illuminated_fraction(utc(2026, 12, 9, 0, 52)) < 0.01);
    assert!((astro::illuminated_fraction(utc(2026, 12, 17, 5, 42)) - 0.5).abs() < 0.01);
    assert!(astro::illuminated_fraction(utc(2026, 12, 24, 1, 28)) > 0.99);
}

#[test]
fn principal_name_covers_its_local_day_only() {
    let w = widget(UTC_HOME);
    assert_eq!(w.reading(utc(2026, 12, 24, 0, 0), 1).name, "Full Moon");
    assert_eq!(w.reading(utc(2026, 12, 24, 23, 0), 1).name, "Full Moon");
    assert_eq!(
        w.reading(utc(2026, 12, 23, 23, 0), 1).name,
        "Waxing Gibbous"
    );
    assert_eq!(w.reading(utc(2026, 12, 25, 1, 0), 1).name, "Waning Gibbous");
}

/// Summed brightness of the left and right halves of the glyph.
fn halves(step: u8, waxing: bool, southern: bool) -> (u32, u32) {
    let grid = glyph::test_pixels(20, step, waxing, southern);
    let sum = |cols: std::ops::Range<usize>| {
        grid.iter()
            .flat_map(|row| row[cols.clone()].iter())
            .flatten()
            .map(|&(r, _, _)| u32::from(r))
            .sum()
    };
    (sum(0..10), sum(10..20))
}

#[test]
fn lit_side_follows_direction_and_hemisphere() {
    let (left, right) = halves(3, true, false);
    assert!(right > left);
    let (left, right) = halves(3, false, false);
    assert!(left > right);
    let (left, right) = halves(3, true, true);
    assert!(left > right);
}

#[test]
fn coverage_rounds_to_tenths_and_brightens() {
    assert_eq!(glyph::coverage_step(0.04), 0);
    assert_eq!(glyph::coverage_step(0.76), 8);
    assert_eq!(glyph::coverage_step(0.99), 10);
    let total = |step| {
        let (l, r) = halves(step, true, false);
        l + r
    };
    for step in 1..=10 {
        assert!(total(step) > total(step - 1), "step {step}");
    }
}

#[test]
fn layout_fits_every_pane_size() {
    let w = widget(UTC_HOME);
    let now = utc(2026, 12, 19, 12, 0);
    for width in [18, 24, 31, 40, 70, 120] {
        for height in 1..50 {
            let lines = w.compose(width, height, height >= 30, now);
            assert!(lines.len() <= usize::from(height), "{width}x{height}");
        }
    }
}

#[test]
fn roomy_pane_shows_all_four_phases() {
    let text: String = widget(UTC_HOME)
        .compose(40, 24, false, utc(2026, 12, 19, 20, 0))
        .iter()
        .map(|l| l.to_string() + "\n")
        .collect();
    for needle in [
        "Testville",
        "76% illuminated",
        "Waxing Gibbous",
        "Full Moon      Thu Dec 24  01:28",
        "Third Quarter",
        "New Moon",
        "First Quarter",
    ] {
        assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
    }
}

#[test]
fn title_is_one_word_and_render_does_not_panic() {
    let w = widget(UTC_HOME);
    assert_eq!(w.display_name(), "MoonPhase");
    let mut terminal = Terminal::new(TestBackend::new(40, 26)).unwrap();
    terminal.draw(|f| w.render(f, f.area(), true)).unwrap();
    assert!(buffer_text(terminal.backend().buffer()).contains("MoonPhase"));
}

#[test]
fn seed_and_wizard_output_parse() {
    use crate::wizard::descriptor::WizardValue;
    let seed: MoonPhaseConfig =
        toml::from_str(crate::config::DEFAULT_MOONPHASE_TOML).expect("seed parses");
    assert!(seed.latitude.is_some());
    let values = [
        ("label", WizardValue::Text("Testville".into())),
        ("latitude", WizardValue::Text("-33".into())),
        ("longitude", WizardValue::Text("151.2".into())),
        ("timezone", WizardValue::Text(String::new())),
    ]
    .map(|(k, v)| (k.to_string(), v))
    .into();
    let written: MoonPhaseConfig =
        toml::from_str(&render_toml(&values, None)).expect("wizard output parses");
    assert_eq!(written.latitude, Some(-33.0));
    assert_eq!(written.timezone, None);
}

fn body(w: &MoonPhaseWidget, height: u16) -> Vec<String> {
    w.compose(40, height, false, utc(2026, 12, 19, 20, 0))
        .iter()
        .map(|l| l.to_string())
        .collect()
}

#[test]
fn blank_row_sits_above_the_city_name() {
    let lines = body(&widget(UTC_HOME), 24);
    assert_eq!(&lines[..3], ["", "Testville", ""]);
}

#[test]
fn tight_pane_scrolls_the_upcoming_list() {
    let mut w = widget(UTC_HOME);
    let press = |w: &mut MoonPhaseWidget, code| w.handle_key(KeyEvent::from(code));
    let top = body(&w, 17);
    assert_eq!(&top[..2], ["", "Testville"]);
    assert!(top.iter().any(|l| l.contains('▼')), "{top:?}");
    assert!(!top.iter().any(|l| l.starts_with("First Quarter")));

    for _ in 0..10 {
        assert_eq!(press(&mut w, KeyCode::Down), EventResult::Handled);
    }
    let end = body(&w, 17);
    assert!(end.last().unwrap().starts_with("First Quarter"), "{end:?}");
    assert!(end.iter().any(|l| l.contains('▲')));

    press(&mut w, KeyCode::Char('k'));
    assert!(!body(&w, 17).last().unwrap().starts_with("First Quarter"));
}

#[test]
fn keys_fall_through_when_the_list_fits() {
    let mut w = widget(UTC_HOME);
    body(&w, 30);
    let result = w.handle_key(KeyEvent::from(KeyCode::Down));
    assert_eq!(result, EventResult::Ignored);
}
