//! Daily time windows like `"08:00-23:00"`, or across midnight like `"22:00-06:00"`.

use std::fmt;
use std::str::FromStr;

use chrono::NaiveTime;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimeWindow {
    pub start: NaiveTime,
    pub end: NaiveTime,
}

impl TimeWindow {
    /// `true` if `t` lies within the window (start inclusive, end exclusive).
    /// If the end is before the start, the window spans midnight.
    pub fn contains(&self, t: NaiveTime) -> bool {
        if self.start == self.end {
            true
        } else if self.start < self.end {
            t >= self.start && t < self.end
        } else {
            t >= self.start || t < self.end
        }
    }
}

impl FromStr for TimeWindow {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (a, b) = s
            .split_once('-')
            .ok_or_else(|| format!("time window '{s}': expected 'HH:MM-HH:MM'"))?;
        let parse = |x: &str| {
            NaiveTime::parse_from_str(x.trim(), "%H:%M")
                .map_err(|e| format!("time window '{s}': '{x}' is not a valid time ({e})"))
        };
        Ok(TimeWindow { start: parse(a)?, end: parse(b)? })
    }
}

impl fmt::Display for TimeWindow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.start.format("%H:%M"), self.end.format("%H:%M"))
    }
}

impl Serialize for TimeWindow {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for TimeWindow {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).unwrap()
    }

    #[test]
    fn daytime_window() {
        let w: TimeWindow = "08:00-23:00".parse().unwrap();
        assert!(w.contains(t(8, 0)));
        assert!(w.contains(t(22, 59)));
        assert!(!w.contains(t(23, 0)));
        assert!(!w.contains(t(3, 0)));
    }

    #[test]
    fn overnight_window() {
        let w: TimeWindow = "22:00-06:00".parse().unwrap();
        assert!(w.contains(t(23, 30)));
        assert!(w.contains(t(5, 59)));
        assert!(!w.contains(t(6, 0)));
        assert!(!w.contains(t(12, 0)));
    }

    #[test]
    fn rejects_garbage() {
        assert!("8-23".parse::<TimeWindow>().is_err());
        assert!("08:00".parse::<TimeWindow>().is_err());
    }
}
