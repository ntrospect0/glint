// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 ntrospect0

//! MoonPhase widget: a half-block moon, the illuminated percentage, the
//! phase name and the coming principal phases.
//!
//! Phase instants are the same everywhere on Earth. The configured
//! location sets the zone they are shown in (when `timezone` is given)
//! and turns the glyph upside down south of the equator.
//!
//! // ViewTier deviation: the layout is sized from the pane's rows and
//! columns, since the glyph scales continuously; only `Full` is consulted,
//! to allow a larger moon and a longer list.

pub mod astro;
pub mod glyph;

use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, FixedOffset, Local, Utc};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::{
    layout::{Alignment, Rect},
    style::Modifier,
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Paragraph},
    Frame,
};
use serde::Deserialize;

use crate::geolocation::{self, GeoLocation};
use crate::text::toml_quote;
use crate::theme::{ColorScheme, Theme};
use crate::timezone::Zone;
use crate::ui::{apply_title_row, MetadataEmphasis};

use super::{AppContext, EventResult, ViewTier, Widget};
use astro::{PhaseEvent, PrincipalPhase};

pub const KIND: &str = "moonphase";
const TITLE: &str = "MoonPhase";

/// Glyph widths to choose from, largest first. Each is half as many rows.
const DIAMETERS: [u16; 6] = [28, 24, 20, 16, 12, 8];
/// Largest glyph outside the `Full` tier.
const STANDARD_MAX_DIAMETER: u16 = 20;
/// The list and then the header give up rows before the glyph drops below this.
const PREFERRED_MIN_DIAMETER: u16 = 12;
/// List rows kept visible, and scrollable, in a tight pane.
const MIN_LIST_ROWS: u16 = 2;
const UPCOMING: usize = 4;
const UPCOMING_FULL: usize = 8;

/// Loaded from `~/.config/glint/moonphase.toml`.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct MoonPhaseConfig {
    pub label: Option<String>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    /// IANA zone for the listed times. `None` = system local time.
    pub timezone: Option<String>,
    /// IP-geolocate when latitude or longitude is missing.
    pub auto_locate: bool,
    pub colors: ColorScheme,
    pub shortcuts: Vec<char>,
}

impl Default for MoonPhaseConfig {
    fn default() -> Self {
        Self {
            label: None,
            latitude: None,
            longitude: None,
            timezone: None,
            auto_locate: true,
            colors: ColorScheme::default(),
            shortcuts: Vec::new(),
        }
    }
}

/// Everything the body shows that depends on the clock.
struct Reading {
    percent: u8,
    step: u8,
    waxing: bool,
    name: &'static str,
    upcoming: Vec<PhaseEvent>,
}

#[derive(Default)]
struct State {
    location: Option<GeoLocation>,
    locating: bool,
    /// What was on screen at the last redraw request.
    shown: Option<(u8, &'static str, DateTime<Utc>)>,
    dirty: bool,
    /// First upcoming entry on screen.
    scroll: usize,
    /// Set by each layout; zero when every entry fits.
    max_scroll: usize,
}

pub struct MoonPhaseWidget {
    id: String,
    instance: String,
    display_name: String,
    config: MoonPhaseConfig,
    zone: Option<Zone>,
    state: Arc<Mutex<State>>,
    app_theme: Arc<Theme>,
    theme: Theme,
    shortcut: Option<char>,
    shortcut_prefs: Vec<char>,
}

impl MoonPhaseWidget {
    pub fn with_config(instance: String, config: MoonPhaseConfig, app_theme: Arc<Theme>) -> Self {
        let zone = config.timezone.as_deref().and_then(|name| {
            let zone = Zone::parse(name);
            if zone.is_none() {
                tracing::warn!(timezone = %name, "unknown IANA timezone, using system local time");
            }
            zone
        });
        let location = match (config.latitude, config.longitude) {
            (Some(latitude), Some(longitude)) => {
                let label = config
                    .label
                    .clone()
                    .unwrap_or_else(|| format!("{latitude:.3}, {longitude:.3}"));
                Some(GeoLocation {
                    latitude,
                    longitude,
                    city: label.clone(),
                    city_admin: label.clone(),
                    label,
                    timezone: None,
                })
            }
            _ => None,
        };
        let (id, display_name) = if instance == "main" {
            (KIND.to_string(), TITLE.to_string())
        } else {
            (
                format!("{KIND}@{instance}"),
                format!("{TITLE} ({instance})"),
            )
        };
        let shortcut_prefs = if config.shortcuts.is_empty() {
            vec!['o', 'n', 'p']
        } else {
            config.shortcuts.clone()
        };
        let theme = app_theme.with_overrides(&config.colors);
        Self {
            id,
            instance,
            display_name,
            config,
            zone,
            state: Arc::new(Mutex::new(State {
                location,
                ..State::default()
            })),
            app_theme,
            theme,
            shortcut: None,
            shortcut_prefs,
        }
    }

    fn local_time(&self, at: DateTime<Utc>) -> DateTime<FixedOffset> {
        match &self.zone {
            Some(zone) => zone.convert(at),
            None => at.with_timezone(&Local).fixed_offset(),
        }
    }

    fn reading(&self, now: DateTime<Utc>, count: usize) -> Reading {
        let (previous, upcoming) = astro::around(now, count.max(1));
        let next = upcoming[0];
        let fraction = astro::illuminated_fraction(now);
        let today = self.local_time(now).date_naive();
        let is_today = |e: &PhaseEvent| self.local_time(e.at).date_naive() == today;
        // A principal phase names the whole local day it falls on.
        let name = if is_today(&previous) {
            previous.phase.name()
        } else if is_today(&next) {
            next.phase.name()
        } else {
            match next.phase {
                PrincipalPhase::FirstQuarter => "Waxing Crescent",
                PrincipalPhase::Full => "Waxing Gibbous",
                PrincipalPhase::ThirdQuarter => "Waning Gibbous",
                PrincipalPhase::New => "Waning Crescent",
            }
        };
        Reading {
            percent: (fraction * 100.0).round() as u8,
            step: glyph::coverage_step(fraction),
            waxing: next.phase.ends_waxing_stretch(),
            name,
            upcoming,
        }
    }

    /// Lay the body out for a `width` × `height` area inside the border.
    fn compose(
        &self,
        width: u16,
        height: u16,
        full: bool,
        now: DateTime<Utc>,
    ) -> Vec<Line<'static>> {
        let count = if full { UPCOMING_FULL } else { UPCOMING };
        let reading = self.reading(now, count);
        let (label, southern) = {
            let st = self.state.lock().expect("moonphase state poisoned");
            let label = match &st.location {
                Some(l) => Some(l.label.clone()),
                None => st.locating.then(|| "Locating…".to_string()),
            };
            (
                label,
                st.location.as_ref().is_some_and(|l| l.latitude < 0.0),
            )
        };

        let max_diameter = if full {
            DIAMETERS[0]
        } else {
            STANDARD_MAX_DIAMETER
        };
        let largest_in = |rows: u16| {
            DIAMETERS
                .into_iter()
                .find(|&d| d <= max_diameter && d <= width && d / 2 <= rows)
        };
        // Rows for percent + name, and the gap under the glyph.
        const CAPTION: u16 = 3;
        // Gap and heading above the list.
        const LIST_CHROME: u16 = 2;
        // Header sizes in rows, roomiest first: blank, label, blank.
        let heads: &[u16] = if label.is_some() {
            &[3, 2, 1, 0]
        } else {
            &[1, 0]
        };
        let fit = |head: u16, entries: u16| {
            largest_in(height.saturating_sub(head + CAPTION + LIST_CHROME + entries))
        };
        let preferred = |head, entries| {
            fit(head, entries)
                .filter(|&d| d >= PREFERRED_MIN_DIAMETER)
                .map(|d| (head, Some(d)))
        };
        let (head, diameter) = preferred(heads[0], count as u16)
            .or_else(|| heads.iter().find_map(|&h| preferred(h, MIN_LIST_ROWS)))
            .or_else(|| fit(0, 1).map(|d| (0, Some(d))))
            .unwrap_or_else(|| {
                // Text only: one summary line takes the glyph's place.
                let used = 1 + LIST_CHROME + MIN_LIST_ROWS;
                let head = heads.iter().find(|&&h| h + used <= height);
                (head.copied().unwrap_or(0), None)
            });

        let bold = self.theme.text_brilliant.add_modifier(Modifier::BOLD);
        let mut lines: Vec<Line<'static>> = Vec::new();
        if let Some(label) = label.filter(|_| head >= 1) {
            if head >= 2 {
                lines.push(Line::from(""));
            }
            lines.push(Line::from(Span::styled(label, self.theme.text_dim)));
            if head >= 3 {
                lines.push(Line::from(""));
            }
        } else if head >= 1 {
            lines.push(Line::from(""));
        }
        match diameter {
            Some(d) => {
                lines.extend(glyph::render(d, reading.step, reading.waxing, southern));
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    format!("{}% illuminated", reading.percent),
                    self.theme.text_plain,
                )));
                lines.push(Line::from(Span::styled(reading.name, bold)));
            }
            None => lines.push(Line::from(Span::styled(
                format!("{}% {}", reading.percent, reading.name),
                bold,
            ))),
        }

        let room = usize::from(height).saturating_sub(lines.len() + usize::from(LIST_CHROME));
        let shown = room.min(reading.upcoming.len());
        let (offset, max_scroll) = {
            let mut st = self.state.lock().expect("moonphase state poisoned");
            st.max_scroll = if shown == 0 {
                0
            } else {
                reading.upcoming.len() - shown
            };
            st.scroll = st.scroll.min(st.max_scroll);
            (st.scroll, st.max_scroll)
        };
        if shown > 0 {
            // Fixed width, so the heading stays put as the arrows change.
            let up = if offset > 0 { '▲' } else { ' ' };
            let down = if offset < max_scroll { '▼' } else { ' ' };
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                format!("{up} Upcoming {down}"),
                self.theme.text_dim,
            )));
            for event in &reading.upcoming[offset..offset + shown] {
                lines.push(Line::from(Span::styled(
                    event_row(event.phase, self.local_time(event.at), width),
                    self.theme.text_plain,
                )));
            }
        }
        lines
    }

    /// Move the upcoming list; `Ignored` when it all fits.
    fn scroll_list(&self, delta: isize) -> EventResult {
        let mut st = self.state.lock().expect("moonphase state poisoned");
        if st.max_scroll == 0 {
            return EventResult::Ignored;
        }
        st.scroll = st.scroll.saturating_add_signed(delta).min(st.max_scroll);
        st.dirty = true;
        EventResult::Handled
    }

    fn spawn_geolocate(&self) {
        {
            let mut st = self.state.lock().expect("moonphase state poisoned");
            if st.location.is_some() || st.locating {
                return;
            }
            st.locating = true;
            st.dirty = true;
        }
        let state = self.state.clone();
        let label = self.config.label.clone();
        tokio::spawn(async move {
            let result = geolocation::by_ip().await;
            let mut st = state.lock().expect("moonphase state poisoned");
            match result {
                Ok(mut found) => {
                    if let Some(label) = label {
                        found.label = label;
                    }
                    st.location = Some(found);
                    st.locating = false;
                }
                // `locating` stays set so a failed lookup is not retried
                // on every tick; a config reload tries again.
                Err(err) => tracing::warn!(error = %err, "moonphase geolocation failed"),
            }
            st.dirty = true;
        });
    }
}

/// One list row, padded to a fixed width so rows stay column-aligned
/// when centred. Narrow panes get shorter names.
fn event_row(phase: PrincipalPhase, at: DateTime<FixedOffset>, width: u16) -> String {
    if width >= 32 {
        format!("{:<13}  {}", phase.name(), at.format("%a %b %d  %H:%M"))
    } else {
        let short = match phase {
            PrincipalPhase::New => "New",
            PrincipalPhase::FirstQuarter => "1st Qtr",
            PrincipalPhase::Full => "Full",
            PrincipalPhase::ThirdQuarter => "3rd Qtr",
        };
        format!("{short:<7}  {}", at.format("%b %d %H:%M"))
    }
}

#[async_trait]
impl Widget for MoonPhaseWidget {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> &str {
        KIND
    }

    fn instance(&self) -> &str {
        &self.instance
    }

    fn display_name(&self) -> &str {
        &self.display_name
    }

    async fn update(&mut self, _ctx: &AppContext) -> Result<()> {
        if self.config.auto_locate {
            self.spawn_geolocate();
        }
        let reading = self.reading(Utc::now(), 1);
        let shown = Some((reading.percent, reading.name, reading.upcoming[0].at));
        let mut st = self.state.lock().expect("moonphase state poisoned");
        if st.shown != shown {
            st.shown = shown;
            st.dirty = true;
        }
        Ok(())
    }

    fn take_dirty(&mut self) -> bool {
        let mut st = self.state.lock().expect("moonphase state poisoned");
        std::mem::take(&mut st.dirty)
    }

    fn render(&self, frame: &mut Frame, area: Rect, focused: bool) {
        let block = apply_title_row(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(self.theme.border_style(focused)),
            focused,
            &self.display_name,
            None,
            MetadataEmphasis::Default,
            self.shortcut,
            &self.theme,
            area.width,
        );
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let full = ViewTier::from_rect(area) == ViewTier::Full;
        let lines = self.compose(inner.width, inner.height, full, Utc::now());
        frame.render_widget(Paragraph::new(lines).alignment(Alignment::Center), inner);
    }

    fn handle_key(&mut self, key: KeyEvent) -> EventResult {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return EventResult::Ignored;
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.scroll_list(-1),
            KeyCode::Down | KeyCode::Char('j') => self.scroll_list(1),
            _ => EventResult::Ignored,
        }
    }

    fn handle_mouse(&mut self, mouse: MouseEvent, _area: Rect) -> EventResult {
        match mouse.kind {
            MouseEventKind::ScrollUp => self.scroll_list(-1),
            MouseEventKind::ScrollDown => self.scroll_list(1),
            _ => EventResult::Ignored,
        }
    }

    fn keybindings(&self) -> Vec<(&'static str, &'static str)> {
        vec![("↑/↓ / j/k", "scroll upcoming phases")]
    }

    fn handle_command(&mut self, _cmd: &str, _args: &[&str]) -> Result<bool> {
        Ok(false)
    }

    fn config(&self) -> serde_json::Value {
        serde_json::json!({
            "label": self.config.label,
            "latitude": self.config.latitude,
            "longitude": self.config.longitude,
            "timezone": self.config.timezone,
            "auto_locate": self.config.auto_locate,
        })
    }

    fn apply_config(&mut self, config: serde_json::Value) -> Result<()> {
        let new_config: MoonPhaseConfig =
            serde_json::from_value(config).context("invalid moonphase config payload")?;
        // Shortcuts are only assigned at startup, so carry ours across.
        let shortcut = self.shortcut;
        *self = Self::with_config(self.instance.clone(), new_config, self.app_theme.clone());
        self.shortcut = shortcut;
        Ok(())
    }

    fn set_app_theme(&mut self, theme: Arc<Theme>) {
        self.theme = theme.with_overrides(&self.config.colors);
        self.app_theme = theme;
    }

    fn shortcut_preferences(&self) -> &[char] {
        &self.shortcut_prefs
    }

    fn set_shortcut(&mut self, shortcut: Option<char>) {
        self.shortcut = shortcut;
    }

    fn shortcut(&self) -> Option<char> {
        self.shortcut
    }
}

pub fn wizard_descriptor() -> crate::wizard::descriptor::WizardDescriptor {
    use crate::wizard::descriptor::{WizardDescriptor, WizardField, WizardFieldKind, WizardValue};

    fn in_range(v: &WizardValue, limit: f64, name: &str) -> Result<(), String> {
        let WizardValue::Text(s) = v else {
            return Ok(());
        };
        match s.trim().parse::<f64>() {
            _ if s.trim().is_empty() => Ok(()),
            Ok(n) if (-limit..=limit).contains(&n) => Ok(()),
            _ => Err(format!("{name} must be a number within ±{limit}, or blank")),
        }
    }
    fn latitude(v: &WizardValue) -> Result<(), String> {
        in_range(v, 90.0, "Latitude")
    }
    fn longitude(v: &WizardValue) -> Result<(), String> {
        in_range(v, 180.0, "Longitude")
    }
    fn timezone(v: &WizardValue) -> Result<(), String> {
        match v {
            WizardValue::Text(s) if !s.trim().is_empty() && Zone::parse(s.trim()).is_none() => {
                Err("Unknown zone. Use an IANA name such as America/Vancouver, or blank".into())
            }
            _ => Ok(()),
        }
    }
    let text = |key, label, help, placeholder, validate| WizardField {
        key,
        label,
        help,
        required: false,
        kind: WizardFieldKind::Text {
            default: None,
            placeholder: Some(placeholder),
        },
        validate,
    };

    WizardDescriptor {
        display_name: TITLE,
        blurb: "Moon phase, illumination and upcoming phase times, computed \
                offline. Leave latitude/longitude blank to use IP geolocation.",
        load_from_toml: None,
        render_toml: Some(render_toml),
        fields: vec![
            text(
                "label",
                "Location label",
                "Name shown above the moon.",
                "(use geolocation)",
                None,
            ),
            text(
                "latitude",
                "Latitude",
                "Decimal degrees. South of the equator the moon is drawn upside down.",
                "e.g. 49.166",
                Some(latitude as fn(&WizardValue) -> Result<(), String>),
            ),
            text(
                "longitude",
                "Longitude",
                "Decimal degrees.",
                "e.g. -123.133",
                Some(longitude),
            ),
            text(
                "timezone",
                "Time zone",
                "IANA zone for the listed times. Blank uses this computer's time.",
                "(system local time)",
                Some(timezone),
            ),
            WizardField {
                key: "auto_locate",
                label: "IP-geolocate when lat/lon are blank",
                help: "On: the widget asks ipapi.co for your location.",
                required: false,
                kind: WizardFieldKind::Bool { default: true },
                validate: None,
            },
        ],
    }
}

fn render_toml(
    values: &std::collections::HashMap<String, crate::wizard::descriptor::WizardValue>,
    _existing: Option<&str>,
) -> String {
    use crate::wizard::descriptor::WizardValue;
    let text = |key: &str| match values.get(key) {
        Some(WizardValue::Text(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(WizardValue::Number(n)) => Some(n.to_string()),
        _ => None,
    };
    let mut out = String::from("# Generated by `glint --setup`. Hand-edit freely.\n\n");
    for key in ["label", "timezone"] {
        if let Some(value) = text(key) {
            out.push_str(&format!("{key} = {}\n", toml_quote(&value)));
        }
    }
    for key in ["latitude", "longitude"] {
        if let Some(value) = text(key).and_then(|s| s.parse::<f64>().ok()) {
            out.push_str(&format!("{key} = {value:?}\n"));
        }
    }
    if let Some(WizardValue::Bool(b)) = values.get("auto_locate") {
        out.push_str(&format!("auto_locate = {b}\n"));
    }
    out
}

pub fn build(ctx: &super::WidgetCtx) -> Box<dyn super::Widget> {
    let config: MoonPhaseConfig =
        crate::config::load_widget_toml_for_instance(KIND, &ctx.instance).unwrap_or_default();
    Box::new(MoonPhaseWidget::with_config(
        ctx.instance.clone(),
        config,
        ctx.theme.clone(),
    ))
}

#[cfg(test)]
mod tests;
