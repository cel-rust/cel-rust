//! Timestamp representation used by CEL values.

use std::cmp::Ordering;
use std::str::FromStr;
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime, UtcOffset};

/// A timestamp with nanosecond precision and an explicit offset.
///
/// Unlike `time::OffsetDateTime`, this can retain an RFC 3339 leap second.
#[derive(Clone, Copy, Debug)]
pub struct Timestamp {
    datetime: OffsetDateTime,
    leap_second: bool,
}

impl Timestamp {
    /// Returns the underlying date and time. A leap second is represented as
    /// the preceding second with the same fractional part.
    pub fn as_offset_datetime(&self) -> OffsetDateTime {
        self.datetime
    }

    /// Returns whether this timestamp represents an RFC 3339 leap second.
    pub fn is_leap_second(&self) -> bool {
        self.leap_second
    }

    pub(crate) fn checked_to_offset(self, offset: UtcOffset) -> Option<Self> {
        Some(Self {
            datetime: self.datetime.checked_to_offset(offset)?,
            ..self
        })
    }

    pub(crate) fn checked_add(self, duration: Duration) -> Option<Self> {
        if !self.leap_second {
            return Some(Self::from(self.datetime.checked_add(duration)?));
        }
        let fraction =
            i128::from(self.datetime.nanosecond()) + 1_000_000_000 + duration.whole_nanoseconds();
        let start = self.datetime.replace_nanosecond(0).ok()?;
        if (1_000_000_000..2_000_000_000).contains(&fraction) {
            return Some(Self {
                datetime: start
                    .replace_nanosecond((fraction - 1_000_000_000) as u32)
                    .ok()?,
                leap_second: true,
            });
        }
        let nanos = if fraction >= 2_000_000_000 {
            fraction - 1_000_000_000
        } else {
            fraction
        };
        Some(Self::from(
            start.checked_add(Self::duration_from_nanos(nanos)?)?,
        ))
    }

    pub(crate) fn checked_sub(self, duration: Duration) -> Option<Self> {
        self.checked_add(duration.checked_neg()?)
    }

    pub(crate) fn duration_since(self, other: Self) -> Option<Duration> {
        let a = self.datetime.unix_timestamp_nanos() + i128::from(self.leap_second) * 1_000_000_000;
        let b =
            other.datetime.unix_timestamp_nanos() + i128::from(other.leap_second) * 1_000_000_000;
        Self::duration_from_nanos(a - b)
    }

    fn duration_from_nanos(nanos: i128) -> Option<Duration> {
        let seconds = i64::try_from(nanos / 1_000_000_000).ok()?;
        let subsecond = i32::try_from(nanos % 1_000_000_000).ok()?;
        Some(Duration::new(seconds, subsecond))
    }

    pub(crate) fn to_rfc3339(self) -> Option<String> {
        let value = if self.datetime.offset().whole_seconds() % 60 == 0 {
            self
        } else {
            self.checked_to_offset(UtcOffset::UTC)?
        };
        let dt = value.datetime;
        let second = if self.leap_second { 60 } else { dt.second() };
        let frac = if dt.nanosecond() == 0 {
            String::new()
        } else {
            let digits = format!("{:09}", dt.nanosecond());
            format!(".{}", digits.trim_end_matches('0'))
        };
        let offset = dt.offset().whole_seconds();
        let zone = if offset == 0 {
            "Z".to_owned()
        } else {
            let sign = if offset < 0 { '-' } else { '+' };
            let offset = offset.unsigned_abs();
            format!("{sign}{:02}:{:02}", offset / 3600, offset % 3600 / 60)
        };
        let year = if dt.year() < 0 {
            format!("-{:04}", dt.year().unsigned_abs())
        } else if dt.year() > 9999 {
            format!("+{:04}", dt.year())
        } else {
            format!("{:04}", dt.year())
        };
        Some(format!(
            "{year}-{:02}-{:02}T{:02}:{:02}:{second:02}{frac}{zone}",
            u8::from(dt.month()),
            dt.day(),
            dt.hour(),
            dt.minute(),
        ))
    }
}

impl From<OffsetDateTime> for Timestamp {
    fn from(datetime: OffsetDateTime) -> Self {
        Self {
            datetime,
            leap_second: false,
        }
    }
}

impl Default for Timestamp {
    fn default() -> Self {
        Self::from(OffsetDateTime::UNIX_EPOCH)
    }
}

impl std::fmt::Display for Timestamp {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let value = self.to_rfc3339().ok_or(std::fmt::Error)?;
        formatter.write_str(&value)
    }
}

impl std::hash::Hash for Timestamp {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (
            self.datetime.unix_timestamp(),
            self.leap_second,
            self.datetime.nanosecond(),
        )
            .hash(state);
    }
}

impl FromStr for Timestamp {
    type Err = time::error::Parse;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let mut normalized = input.to_owned();
        let signed = input
            .strip_prefix('-')
            .map(|rest| (rest, -1))
            .or_else(|| input.strip_prefix('+').map(|rest| (rest, 1)));
        let year = if let Some((rest, sign)) = signed {
            if let Some(end) = rest.find('-') {
                if let Ok(year) = rest[..end].parse::<i32>() {
                    normalized.replace_range(..=end, "2000");
                    Some(sign * year)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        let leap_second = normalized.as_bytes().get(17..19) == Some(b"60");
        if leap_second {
            normalized.replace_range(17..19, "59");
        }
        let mut datetime = OffsetDateTime::parse(&normalized, &Rfc3339)?;
        if let Some(year) = year {
            datetime = datetime
                .replace_year(year)
                .map_err(time::error::TryFromParsed::from)
                .map_err(time::error::Parse::from)?;
        }
        Ok(Self {
            datetime,
            leap_second,
        })
    }
}

impl PartialEq for Timestamp {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Timestamp {}

impl PartialOrd for Timestamp {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Timestamp {
    fn cmp(&self, other: &Self) -> Ordering {
        (
            self.datetime.unix_timestamp(),
            self.leap_second,
            self.datetime.nanosecond(),
        )
            .cmp(&(
                other.datetime.unix_timestamp(),
                other.leap_second,
                other.datetime.nanosecond(),
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::Timestamp;
    use time::{OffsetDateTime, UtcOffset};

    #[test]
    fn signed_years_round_trip_and_validate_calendar_dates() {
        for text in [
            "-0001-12-31T23:59:59Z",
            "+10000-01-01T00:00:00.123456789Z",
            "+10000-02-29T00:00:00Z",
        ] {
            let timestamp: Timestamp = text.parse().unwrap();
            assert_eq!(timestamp.to_string(), text);
        }
        assert!("+10001-02-29T00:00:00Z".parse::<Timestamp>().is_err());
        assert!("+1000000-01-01T00:00:00Z".parse::<Timestamp>().is_err());
        assert!("-2147483648-01-01T00:00:00Z".parse::<Timestamp>().is_err());
    }

    #[test]
    fn seconds_in_offset_serialize_as_the_same_utc_instant() {
        let offset = UtcOffset::from_whole_seconds(31).unwrap();
        let timestamp = Timestamp::from(OffsetDateTime::UNIX_EPOCH.to_offset(offset));
        let wrapped = crate::Timestamp::from(timestamp);
        assert_eq!(timestamp.to_string(), "1970-01-01T00:00:00Z");
        assert_eq!(
            crate::to_value(wrapped).unwrap(),
            crate::Value::Timestamp(timestamp)
        );
    }

    #[test]
    fn leap_second_comparison_and_arithmetic_match_offset_variants() {
        let leap: Timestamp = "1998-12-31T23:59:60.25Z".parse().unwrap();
        let offset: Timestamp = "1998-12-31T18:59:60.25-05:00".parse().unwrap();
        let midnight: Timestamp = "1999-01-01T00:00:00.25Z".parse().unwrap();
        assert_eq!(leap, offset);
        assert!(leap < midnight);
        assert_eq!(leap.duration_since(midnight), Some(time::Duration::ZERO));
        assert_eq!(
            leap.checked_add(time::Duration::milliseconds(750)),
            Some("1999-01-01T00:00:00Z".parse().unwrap())
        );
    }
}
