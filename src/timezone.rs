// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 ntrospect0

//! Named IANA time zones, resolved from the operating system's zone
//! database. Governments change their rules at short notice, and the OS
//! picks those changes up without a glint release. Platforms with no
//! system database fall back to the copy bundled with `jiff`.

use chrono::{DateTime, FixedOffset, Offset, Utc};

/// A named zone such as `"America/Vancouver"`.
#[derive(Debug, Clone)]
pub struct Zone {
    name: String,
    rules: jiff::tz::TimeZone,
}

impl Zone {
    /// `None` when the name is not a known zone.
    pub fn parse(name: &str) -> Option<Self> {
        let rules = jiff::tz::TimeZone::get(name).ok()?;
        Some(Self {
            name: name.to_string(),
            rules,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Wall-clock time in this zone at the instant `at`.
    pub fn convert(&self, at: DateTime<Utc>) -> DateTime<FixedOffset> {
        let offset = jiff::Timestamp::from_second(at.timestamp())
            .ok()
            .and_then(|ts| FixedOffset::east_opt(self.rules.to_offset(ts).seconds()))
            .unwrap_or_else(|| Utc.fix());
        at.with_timezone(&offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Timelike};

    #[test]
    fn converts_across_daylight_saving() {
        let zone = Zone::parse("Europe/Berlin").expect("known zone");
        let winter = Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();
        let summer = Utc.with_ymd_and_hms(2025, 7, 15, 12, 0, 0).unwrap();
        assert_eq!(zone.convert(winter).hour(), 13);
        assert_eq!(zone.convert(summer).hour(), 14);
    }

    #[test]
    fn rejects_unknown_names() {
        assert!(Zone::parse("Mars/Olympus_Mons").is_none());
    }
}
