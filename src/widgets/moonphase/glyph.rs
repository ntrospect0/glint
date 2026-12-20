// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 ntrospect0

//! Procedural half-block moon. Two pixel rows share a terminal row via
//! `▀` with independent foreground and background, so pixels are square.

use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};

type Rgb = (u8, u8, u8);

const LIT: Rgb = (232, 230, 214);
const LIT_MARIA: Rgb = (178, 178, 172);
const LIT_CRATER: Rgb = (255, 255, 245);
const DARK: Rgb = (52, 56, 70);
const DARK_MARIA: Rgb = (42, 45, 58);

/// Lunar "seas" as ellipses `(x, y, rx, ry)` on the unit disc, y down.
const MARIA: [(f64, f64, f64, f64); 7] = [
    (-0.30, -0.42, 0.30, 0.24),
    (0.18, -0.34, 0.20, 0.18),
    (0.36, -0.05, 0.24, 0.20),
    (0.55, 0.22, 0.14, 0.18),
    (-0.55, 0.00, 0.20, 0.36),
    (-0.15, 0.34, 0.24, 0.17),
    (0.62, -0.30, 0.10, 0.10),
];
const CRATER: (f64, f64, f64, f64) = (-0.08, 0.70, 0.09, 0.09);
/// Samples per pixel axis, to soften the shadow edge.
const SUPERSAMPLE: u32 = 4;

fn inside(x: f64, y: f64, (cx, cy, rx, ry): (f64, f64, f64, f64)) -> bool {
    ((x - cx) / rx).powi(2) + ((y - cy) / ry).powi(2) <= 1.0
}

fn mix(a: Rgb, b: Rgb, f: f64) -> Rgb {
    let channel = |a: u8, b: u8| (f64::from(a) + (f64::from(b) - f64::from(a)) * f).round() as u8;
    (channel(a.0, b.0), channel(a.1, b.1), channel(a.2, b.2))
}

/// Round an illuminated fraction to the nearest tenth, `0..=10`.
pub fn coverage_step(fraction: f64) -> u8 {
    (fraction.clamp(0.0, 1.0) * 10.0).round() as u8
}

/// A `diameter`-pixel square, row-major; `None` is outside the disc.
/// Seen from the southern hemisphere the whole face is turned 180°.
fn pixels(diameter: u16, step: u8, waxing: bool, southern: bool) -> Vec<Vec<Option<Rgb>>> {
    let n = f64::from(diameter);
    let unit = |i: f64| i / n * 2.0 - 1.0;
    // x-position of the shadow edge at the equator, waxing moon.
    let edge = 1.0 - 2.0 * f64::from(step) / 10.0;

    let mut grid: Vec<Vec<Option<Rgb>>> = (0..diameter)
        .map(|row| {
            (0..diameter)
                .map(|col| {
                    let (x, y) = (unit(f64::from(col) + 0.5), unit(f64::from(row) + 0.5));
                    if x * x + y * y > 1.02 {
                        return None;
                    }
                    let mut hits = 0;
                    for i in 0..SUPERSAMPLE {
                        for j in 0..SUPERSAMPLE {
                            let sub = |k: u32| (f64::from(k) + 0.5) / f64::from(SUPERSAMPLE);
                            let sx = unit(f64::from(col) + sub(i));
                            let sy = unit(f64::from(row) + sub(j));
                            let toward_light = if waxing { sx } else { -sx };
                            if toward_light >= edge * (1.0 - sy * sy).max(0.0).sqrt() {
                                hits += 1;
                            }
                        }
                    }
                    let lit_share = match step {
                        0 => 0.0,
                        10 => 1.0,
                        _ => f64::from(hits) / f64::from(SUPERSAMPLE * SUPERSAMPLE),
                    };
                    let (mut lit, dark) = if MARIA.iter().any(|&m| inside(x, y, m)) {
                        (LIT_MARIA, DARK_MARIA)
                    } else {
                        (LIT, DARK)
                    };
                    if inside(x, y, CRATER) {
                        lit = LIT_CRATER;
                    }
                    Some(mix(dark, lit, lit_share))
                })
                .collect()
        })
        .collect();

    if southern {
        grid.reverse();
        grid.iter_mut().for_each(|row| row.reverse());
    }
    grid
}

/// Render the moon as `diameter / 2` lines, each `diameter` cells wide.
/// `diameter` must be even.
pub fn render(diameter: u16, step: u8, waxing: bool, southern: bool) -> Vec<Line<'static>> {
    let color = |(r, g, b): Rgb| Color::Rgb(r, g, b);
    pixels(diameter, step, waxing, southern)
        .chunks(2)
        .map(|pair| {
            let spans: Vec<Span<'static>> = pair[0]
                .iter()
                .zip(&pair[1])
                .map(|(top, bottom)| match (*top, *bottom) {
                    (Some(t), Some(b)) => {
                        Span::styled("▀", Style::default().fg(color(t)).bg(color(b)))
                    }
                    (Some(t), None) => Span::styled("▀", Style::default().fg(color(t))),
                    (None, Some(b)) => Span::styled("▄", Style::default().fg(color(b))),
                    (None, None) => Span::raw(" "),
                })
                .collect();
            Line::from(spans)
        })
        .collect()
}

#[cfg(test)]
pub(super) fn test_pixels(
    diameter: u16,
    step: u8,
    waxing: bool,
    southern: bool,
) -> Vec<Vec<Option<(u8, u8, u8)>>> {
    pixels(diameter, step, waxing, southern)
}
