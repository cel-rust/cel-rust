use std::fmt;
use std::str::FromStr;
use std::time::{Duration as StdDuration, SystemTime, UNIX_EPOCH};

const NANOS_PER_SECOND: i128 = 1_000_000_000;
const MIN_TIMESTAMP_SECONDS: i64 = -62_135_596_800;
const MAX_TIMESTAMP_SECONDS: i64 = 253_402_300_799;
const MAX_DURATION_SECONDS: i64 = 315_576_000_000;
const MAX_DURATION_NANOS: i128 =
    MAX_DURATION_SECONDS as i128 * NANOS_PER_SECOND + NANOS_PER_SECOND - 1;

/// A date or time value is outside the target range or precision.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RangeError;

impl fmt::Display for RangeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("date or time value is out of range or loses precision")
    }
}

impl std::error::Error for RangeError {}

/// A CEL timestamp, represented as seconds and nanoseconds since the Unix epoch.
///
/// RFC 3339 input is normalized to UTC. Leap seconds are normalized to the
/// following second; the input offset and leap-second spelling are not retained.
#[derive(Clone, Copy, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Timestamp {
    seconds: i64,
    nanos: u32,
}

impl Timestamp {
    /// Constructs a timestamp from normalized protobuf fields.
    ///
    /// # Errors
    ///
    /// Returns [`RangeError`] when `seconds` is outside
    /// `-62135596800..=253402300799` or `nanos` exceeds `999999999`.
    pub fn new(seconds: i64, nanos: u32) -> Result<Self, RangeError> {
        if !(MIN_TIMESTAMP_SECONDS..=MAX_TIMESTAMP_SECONDS).contains(&seconds)
            || nanos >= NANOS_PER_SECOND as u32
        {
            return Err(RangeError);
        }
        Ok(Self { seconds, nanos })
    }

    /// Returns the whole seconds since the Unix epoch, rounded down.
    pub fn seconds(self) -> i64 {
        self.seconds
    }

    /// Returns the nonnegative fractional nanoseconds.
    pub fn nanos(self) -> u32 {
        self.nanos
    }

    /// Returns this instant as a UTC `time::OffsetDateTime`.
    #[cfg(feature = "time")]
    pub fn to_offset_datetime(self) -> time::OffsetDateTime {
        self.as_time()
    }

    fn from_nanos(nanos: i128) -> Result<Self, RangeError> {
        let seconds = i64::try_from(nanos.div_euclid(NANOS_PER_SECOND)).map_err(|_| RangeError)?;
        Self::new(seconds, nanos.rem_euclid(NANOS_PER_SECOND) as u32)
    }

    fn total_nanos(self) -> i128 {
        i128::from(self.seconds) * NANOS_PER_SECOND + i128::from(self.nanos)
    }

    pub(crate) fn checked_add(self, duration: Duration) -> Option<Self> {
        Self::from_nanos(self.total_nanos() + duration.total_nanos()).ok()
    }

    pub(crate) fn checked_sub(self, duration: Duration) -> Option<Self> {
        Self::from_nanos(self.total_nanos() - duration.total_nanos()).ok()
    }

    pub(crate) fn duration_since(self, other: Self) -> Option<Duration> {
        Duration::from_nanos(self.total_nanos() - other.total_nanos()).ok()
    }

    pub(crate) fn as_time(self) -> time::OffsetDateTime {
        time::OffsetDateTime::from_unix_timestamp_nanos(self.total_nanos())
            .expect("validated CEL timestamps fit the internal time representation")
    }
}

/// An RFC 3339 timestamp could not be parsed or is outside CEL's range.
#[derive(Debug, thiserror::Error)]
pub enum TimestampParseError {
    /// The timestamp does not follow RFC 3339.
    #[error("{0}")]
    Invalid(String),
    /// The timestamp is outside CEL's supported range.
    #[error("range error parsing timestamp")]
    OutOfRange,
}

impl FromStr for Timestamp {
    type Err = TimestampParseError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let signed = input
            .strip_prefix('-')
            .map(|rest| (rest, -1))
            .or_else(|| input.strip_prefix('+').map(|rest| (rest, 1)));
        let (normalized, year) = match signed {
            Some((rest, sign)) => match rest.split_once('-') {
                Some((year, suffix)) => match year.parse::<i32>() {
                    Ok(year) => (format!("2000-{suffix}"), Some(sign * year)),
                    Err(_) => (input.to_owned(), None),
                },
                None => (input.to_owned(), None),
            },
            None => (input.to_owned(), None),
        };
        let leap = normalized.as_bytes().get(17..19) == Some(b"60");
        let normalized = if leap {
            match (normalized.get(..17), normalized.get(19..)) {
                (Some(prefix), Some(suffix)) => format!("{prefix}59{suffix}"),
                _ => return Err(TimestampParseError::Invalid("invalid timestamp".to_owned())),
            }
        } else {
            normalized
        };
        let mut datetime = time::OffsetDateTime::parse(
            &normalized,
            &time::format_description::well_known::Rfc3339,
        )
        .map_err(|error| TimestampParseError::Invalid(error.to_string()))?;
        if let Some(year) = year {
            datetime = datetime
                .replace_year(year)
                .map_err(|_| TimestampParseError::OutOfRange)?;
        }
        let seconds = datetime
            .unix_timestamp()
            .checked_add(i64::from(leap))
            .ok_or(TimestampParseError::OutOfRange)?;
        Self::new(seconds, datetime.nanosecond()).map_err(|_| TimestampParseError::OutOfRange)
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = time::OffsetDateTime::from_unix_timestamp(self.seconds)
            .map_err(|_| fmt::Error)?
            .replace_nanosecond(self.nanos)
            .map_err(|_| fmt::Error)?
            .format(&time::format_description::well_known::Rfc3339)
            .map_err(|_| fmt::Error)?;
        f.write_str(&value)
    }
}

impl fmt::Debug for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl TryFrom<SystemTime> for Timestamp {
    type Error = RangeError;

    fn try_from(value: SystemTime) -> Result<Self, Self::Error> {
        let nanos = match value.duration_since(UNIX_EPOCH) {
            Ok(duration) => i128::try_from(duration.as_nanos()).map_err(|_| RangeError)?,
            Err(error) => -i128::try_from(error.duration().as_nanos()).map_err(|_| RangeError)?,
        };
        Self::from_nanos(nanos)
    }
}

impl TryFrom<Timestamp> for SystemTime {
    type Error = RangeError;

    fn try_from(value: Timestamp) -> Result<Self, Self::Error> {
        let nanos = value.total_nanos();
        let magnitude = nanos.unsigned_abs();
        let duration = StdDuration::new(
            u64::try_from(magnitude / NANOS_PER_SECOND as u128).map_err(|_| RangeError)?,
            (magnitude % NANOS_PER_SECOND as u128) as u32,
        );
        let result = if nanos < 0 {
            UNIX_EPOCH.checked_sub(duration)
        } else {
            UNIX_EPOCH.checked_add(duration)
        }
        .ok_or(RangeError)?;
        if Timestamp::try_from(result)? != value {
            return Err(RangeError);
        }
        Ok(result)
    }
}

#[cfg(feature = "time")]
impl TryFrom<time::OffsetDateTime> for Timestamp {
    type Error = RangeError;

    fn try_from(value: time::OffsetDateTime) -> Result<Self, Self::Error> {
        Self::new(value.unix_timestamp(), value.nanosecond())
    }
}

#[cfg(feature = "time")]
impl TryFrom<Timestamp> for time::OffsetDateTime {
    type Error = RangeError;

    fn try_from(value: Timestamp) -> Result<Self, Self::Error> {
        Self::from_unix_timestamp(value.seconds)
            .and_then(|datetime| datetime.replace_nanosecond(value.nanos))
            .map_err(|_| RangeError)
    }
}

#[cfg(feature = "chrono")]
impl<Tz: chrono::TimeZone> TryFrom<chrono::DateTime<Tz>> for Timestamp {
    type Error = RangeError;

    fn try_from(value: chrono::DateTime<Tz>) -> Result<Self, Self::Error> {
        Self::new(value.timestamp(), value.timestamp_subsec_nanos())
    }
}

#[cfg(feature = "chrono")]
impl TryFrom<Timestamp> for chrono::DateTime<chrono::Utc> {
    type Error = RangeError;

    fn try_from(value: Timestamp) -> Result<Self, Self::Error> {
        Self::from_timestamp(value.seconds, value.nanos).ok_or(RangeError)
    }
}

/// A CEL duration, represented as signed protobuf seconds and nanoseconds.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Duration {
    seconds: i64,
    nanos: i32,
}

impl Duration {
    /// Constructs a duration from normalized protobuf fields.
    ///
    /// # Errors
    ///
    /// Returns [`RangeError`] when `seconds` is outside
    /// `-315576000000..=315576000000`, `nanos` is outside
    /// `-999999999..=999999999`, or the fields have opposing signs.
    pub fn new(seconds: i64, nanos: i32) -> Result<Self, RangeError> {
        if !(-MAX_DURATION_SECONDS..=MAX_DURATION_SECONDS).contains(&seconds)
            || !(-999_999_999..=999_999_999).contains(&nanos)
            || (seconds > 0 && nanos < 0)
            || (seconds < 0 && nanos > 0)
        {
            return Err(RangeError);
        }
        Ok(Self { seconds, nanos })
    }

    /// Returns the whole seconds, truncated towards zero.
    pub fn seconds(self) -> i64 {
        self.seconds
    }

    /// Returns fractional nanoseconds with the same sign as the duration.
    pub fn nanos(self) -> i32 {
        self.nanos
    }

    /// Returns this duration as a `time::Duration`.
    #[cfg(feature = "time")]
    pub fn to_time_duration(self) -> time::Duration {
        self.as_time()
    }

    pub(crate) fn from_nanos(nanos: i128) -> Result<Self, RangeError> {
        if !(-MAX_DURATION_NANOS..=MAX_DURATION_NANOS).contains(&nanos) {
            return Err(RangeError);
        }
        Self::new(
            (nanos / NANOS_PER_SECOND) as i64,
            (nanos % NANOS_PER_SECOND) as i32,
        )
    }

    pub(crate) fn total_nanos(self) -> i128 {
        i128::from(self.seconds) * NANOS_PER_SECOND + i128::from(self.nanos)
    }

    pub(crate) fn checked_add(self, other: Self) -> Option<Self> {
        Self::from_nanos(self.total_nanos() + other.total_nanos()).ok()
    }

    pub(crate) fn checked_sub(self, other: Self) -> Option<Self> {
        Self::from_nanos(self.total_nanos() - other.total_nanos()).ok()
    }

    pub(crate) fn from_time(value: time::Duration) -> Result<Self, RangeError> {
        Self::from_nanos(value.whole_nanoseconds())
    }

    pub(crate) fn as_time(self) -> time::Duration {
        time::Duration::new(self.seconds, self.nanos)
    }
}

impl fmt::Display for Duration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&crate::duration::format_duration_seconds(&self.as_time()))
    }
}

impl TryFrom<StdDuration> for Duration {
    type Error = RangeError;

    fn try_from(value: StdDuration) -> Result<Self, Self::Error> {
        let seconds = i64::try_from(value.as_secs()).map_err(|_| RangeError)?;
        Self::new(seconds, value.subsec_nanos() as i32)
    }
}

impl TryFrom<Duration> for StdDuration {
    type Error = RangeError;

    fn try_from(value: Duration) -> Result<Self, Self::Error> {
        if value.seconds < 0 || value.nanos < 0 {
            return Err(RangeError);
        }
        Ok(Self::new(value.seconds as u64, value.nanos as u32))
    }
}

#[cfg(feature = "time")]
impl TryFrom<time::Duration> for Duration {
    type Error = RangeError;

    fn try_from(value: time::Duration) -> Result<Self, Self::Error> {
        Self::from_time(value)
    }
}

#[cfg(feature = "time")]
impl From<Duration> for time::Duration {
    fn from(value: Duration) -> Self {
        value.as_time()
    }
}

#[cfg(feature = "chrono")]
impl TryFrom<chrono::Duration> for Duration {
    type Error = RangeError;

    fn try_from(value: chrono::Duration) -> Result<Self, Self::Error> {
        Self::from_nanos(
            i128::from(value.num_seconds()) * NANOS_PER_SECOND + i128::from(value.subsec_nanos()),
        )
    }
}

#[cfg(feature = "chrono")]
impl TryFrom<Duration> for chrono::Duration {
    type Error = RangeError;

    fn try_from(value: Duration) -> Result<Self, Self::Error> {
        Self::new(value.seconds, value.nanos.unsigned_abs())
            .and_then(|duration| {
                if value.nanos < 0 {
                    Self::new(
                        value.seconds - 1,
                        1_000_000_000 - value.nanos.unsigned_abs(),
                    )
                } else {
                    Some(duration)
                }
            })
            .ok_or(RangeError)
    }
}

#[cfg(test)]
mod tests {
    use super::{Duration, Timestamp};
    use std::time::{Duration as StdDuration, SystemTime, UNIX_EPOCH};

    #[test]
    fn constructors_validate_protobuf_fields() {
        assert!(Timestamp::new(-62_135_596_800, 0).is_ok());
        assert!(Timestamp::new(253_402_300_799, 999_999_999).is_ok());
        assert!(Timestamp::new(-62_135_596_801, 0).is_err());
        assert!(Timestamp::new(253_402_300_800, 0).is_err());
        assert!(Timestamp::new(0, 1_000_000_000).is_err());
        assert!(Duration::new(315_576_000_000, 999_999_999).is_ok());
        assert!(Duration::new(-315_576_000_000, -999_999_999).is_ok());
        assert!(Duration::new(315_576_000_001, 0).is_err());
        assert!(Duration::new(1, -1).is_err());
        assert!(Duration::new(-1, 1).is_err());
    }

    #[test]
    fn system_time_round_trips_before_epoch() {
        let time = UNIX_EPOCH.checked_sub(StdDuration::new(1, 100)).unwrap();
        let timestamp = Timestamp::try_from(time).unwrap();
        assert_eq!((timestamp.seconds(), timestamp.nanos()), (-2, 999_999_900));
        assert_eq!(SystemTime::try_from(timestamp), Ok(time));
    }

    #[test]
    fn system_time_conversion_never_silently_loses_precision() {
        let timestamp = Timestamp::new(0, 1).unwrap();
        if let Ok(time) = SystemTime::try_from(timestamp) {
            assert_eq!(Timestamp::try_from(time), Ok(timestamp));
        }
    }

    #[test]
    fn timestamp_parsing_normalizes_offsets_and_leap_seconds() {
        let leap: Timestamp = "1998-12-31T23:59:60.25-05:00".parse().unwrap();
        assert_eq!(leap.to_string(), "1999-01-01T05:00:00.25Z");
        assert_eq!(format!("{leap:?}"), "1999-01-01T05:00:00.25Z");
        assert!("9999-12-31T23:59:60Z".parse::<Timestamp>().is_err());
        assert!("+é-01-01T00:00:60Z".parse::<Timestamp>().is_err());
        assert!("2020-01-01T00:é60Z".parse::<Timestamp>().is_err());
    }

    #[test]
    fn negative_duration_does_not_convert_to_std() {
        assert!(StdDuration::try_from(Duration::new(0, -1).unwrap()).is_err());
        assert_eq!(
            Duration::try_from(StdDuration::new(3, 5)),
            Ok(Duration::new(3, 5).unwrap())
        );
    }

    #[test]
    fn arithmetic_checks_temporal_bounds() {
        let one = Duration::new(0, 1).unwrap();
        let max_duration = Duration::new(315_576_000_000, 999_999_999).unwrap();
        let min_duration = Duration::new(-315_576_000_000, -999_999_999).unwrap();
        let max_timestamp = Timestamp::new(253_402_300_799, 999_999_999).unwrap();
        let min_timestamp = Timestamp::new(-62_135_596_800, 0).unwrap();

        assert_eq!(max_duration.checked_add(one), None);
        assert_eq!(min_duration.checked_sub(one), None);
        assert_eq!(max_timestamp.checked_add(one), None);
        assert_eq!(min_timestamp.checked_sub(one), None);
        assert_eq!(
            max_timestamp.duration_since(max_timestamp.checked_sub(one).unwrap()),
            Some(one)
        );
    }

    #[cfg(feature = "time")]
    #[test]
    fn time_conversions_preserve_values_and_reject_out_of_range() {
        let duration = time::Duration::new(-1, -3);
        assert_eq!(
            time::Duration::from(Duration::try_from(duration).unwrap()),
            duration
        );
        assert!(Duration::try_from(time::Duration::seconds(315_576_000_001)).is_err());

        let timestamp = Timestamp::new(-1, 999_999_999).unwrap();
        let datetime = time::OffsetDateTime::try_from(timestamp).unwrap();
        assert_eq!(Timestamp::try_from(datetime), Ok(timestamp));
    }

    #[cfg(feature = "chrono")]
    #[test]
    fn chrono_conversions_preserve_negative_fraction_and_reject_leap_seconds() {
        let duration = Duration::new(-1, -3).unwrap();
        let chrono_duration = chrono::Duration::try_from(duration).unwrap();
        assert_eq!(Duration::try_from(chrono_duration), Ok(duration));

        let timestamp = Timestamp::new(-1, 999_999_999).unwrap();
        let datetime = chrono::DateTime::<chrono::Utc>::try_from(timestamp).unwrap();
        assert_eq!(Timestamp::try_from(datetime), Ok(timestamp));
        let leap = chrono::DateTime::<chrono::Utc>::from_timestamp(59, 1_000_000_000).unwrap();
        assert!(Timestamp::try_from(leap).is_err());
    }
}
