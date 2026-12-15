use crate::common::traits::{Adder, Comparer, Subtractor, Zeroer};
use crate::common::types::{CelDuration, CelInt, CelString, Type};
use crate::common::value::{CowVal, StaticVal, Val};
use crate::Timestamp as DateTime;
use crate::{ExecutionError, Value};
use std::any::Any;
use std::cmp::Ordering;
use time::UtcOffset;

/// A CEL `google.protobuf.Timestamp`, of type
/// [`TIMESTAMP_TYPE`](super::TIMESTAMP_TYPE).
///
/// A `duration` adds to and subtracts from it, and subtracting another
/// `timestamp` yields a `duration`. A `timestamp` must lie between years 1
/// and 9999, as the spec requires, so an operation whose result doesn't
/// fails. It only compares, and is only equal, to another `timestamp`.
#[derive(Clone, Debug, PartialEq)]
pub struct Timestamp(DateTime);

impl Timestamp {
    /// The underlying CEL timestamp.
    pub fn into_inner(self) -> DateTime {
        self.0
    }

    /// A reference to the underlying CEL timestamp.
    pub fn inner(&self) -> &DateTime {
        &self.0
    }

    /// Formats like cel-go's `Timestamp.ConvertToType(StringType)`: UTC,
    /// always `Z`, and a trimmed fractional part (dropped when it's zero).
    pub(crate) fn to_rfc3339_nano(&self) -> Result<String, ExecutionError> {
        Ok(self.0.to_string())
    }
}

impl Val for Timestamp {
    fn get_type(&self) -> &Type {
        <Self as Val>::cel_type()
    }

    fn cel_type() -> &'static Type {
        &super::TIMESTAMP_TYPE
    }

    fn as_adder<'b, 'v>(&'b self) -> Option<&'b (dyn Adder + 'v)>
    where
        Self: 'v,
    {
        Some(self)
    }

    fn as_comparer(&self) -> Option<&dyn Comparer> {
        Some(self)
    }

    fn as_subtractor<'b, 'v>(&'b self) -> Option<&'b (dyn Subtractor + 'v)>
    where
        Self: 'v,
    {
        Some(self)
    }

    fn as_zeroer(&self) -> Option<&dyn Zeroer> {
        Some(self)
    }

    fn equals(&self, other: &dyn Val) -> bool {
        other
            .downcast_ref::<Self>()
            .is_some_and(|other| self.0 == other.0)
    }

    fn clone_as_boxed<'v>(&self) -> Box<dyn Val + 'v>
    where
        Self: 'v,
    {
        Box::new(Timestamp(self.0))
    }

    fn as_any(&self) -> Option<&dyn Any> {
        Some(self)
    }
}

impl StaticVal for Timestamp {}

impl Timestamp {
    /// `self` moved by `d` with `shift`, or an `op` overflow when the result
    /// is past CEL's range, or past the backend's, which a timestamp or duration
    /// from the host can reach.
    fn shifted(
        &self,
        op: &'static str,
        d: &CelDuration,
        shift: fn(DateTime, crate::Duration) -> Option<DateTime>,
    ) -> Result<Self, ExecutionError> {
        shift(self.0, *d.inner()).map(Self).ok_or_else(|| {
            ExecutionError::Overflow(
                op,
                (self as &dyn Val).try_into().unwrap_or(Value::Null),
                (d as &dyn Val).try_into().unwrap_or(Value::Null),
            )
        })
    }
}

impl Adder for Timestamp {
    fn add<'b, 'v>(&'b self, rhs: &(dyn Val + 'v)) -> Result<CowVal<'b, 'v>, ExecutionError>
    where
        Self: 'v,
    {
        if let Some(rhs) = rhs.downcast_ref::<CelDuration>() {
            let result = self.shifted("add", rhs, DateTime::checked_add)?;
            Ok(CowVal::owned(result))
        } else {
            Err(ExecutionError::UnsupportedBinaryOperator(
                "add",
                (self as &dyn Val).try_into().unwrap_or(Value::Null),
                rhs.try_into().unwrap_or(Value::Null),
            ))
        }
    }
}

impl Comparer for Timestamp {
    fn compare(&self, rhs: &dyn Val) -> Result<Ordering, ExecutionError> {
        if let Some(rhs) = rhs.downcast_ref::<Self>() {
            Ok(self.0.cmp(&rhs.0))
        } else {
            Err(ExecutionError::values_not_comparable(self, rhs))
        }
    }
}

impl Subtractor for Timestamp {
    fn sub<'b, 'v>(&'b self, rhs: &(dyn Val + 'v)) -> Result<CowVal<'b, 'v>, ExecutionError>
    where
        Self: 'v,
    {
        if let Some(rhs) = rhs.downcast_ref::<CelDuration>() {
            let result = self.shifted("sub", rhs, DateTime::checked_sub)?;
            Ok(CowVal::owned(result))
        } else if let Some(rhs) = rhs.downcast_ref::<Self>() {
            let result = self.0.duration_since(*rhs.inner()).ok_or_else(|| {
                ExecutionError::Overflow(
                    "sub",
                    (self as &dyn Val).try_into().unwrap_or(Value::Null),
                    (rhs as &dyn Val).try_into().unwrap_or(Value::Null),
                )
            })?;
            Ok(CowVal::owned(CelDuration::from(result)))
        } else {
            Err(ExecutionError::UnsupportedBinaryOperator(
                "sub",
                (self as &dyn Val).try_into().unwrap_or(Value::Null),
                rhs.try_into().unwrap_or(Value::Null),
            ))
        }
    }
}

impl Zeroer for Timestamp {
    fn is_zero_value(&self) -> bool {
        self.0.seconds() == 0 && self.0.nanos() == 0
    }
}

impl From<DateTime> for Timestamp {
    fn from(system_time: DateTime) -> Self {
        Self(system_time)
    }
}

impl From<Timestamp> for DateTime {
    fn from(timestamp: Timestamp) -> Self {
        timestamp.0
    }
}

impl<'v> TryFrom<Box<dyn Val + 'v>> for DateTime {
    type Error = Box<dyn Val + 'v>;

    fn try_from(value: Box<dyn Val + 'v>) -> Result<Self, Self::Error> {
        if let Some(ts) = value.downcast_ref::<Timestamp>() {
            return Ok(ts.0);
        }
        Err(value)
    }
}

impl<'a, 'v> TryFrom<&'a (dyn Val + 'v)> for &'a DateTime {
    type Error = &'a (dyn Val + 'v);

    fn try_from(value: &'a (dyn Val + 'v)) -> Result<Self, Self::Error> {
        if let Some(ts) = value.downcast_ref::<Timestamp>() {
            return Ok(&ts.0);
        }
        Err(value)
    }
}

fn milliseconds(this: &time::OffsetDateTime) -> CelInt {
    CelInt::from((this.nanosecond() / 1_000_000) as i64)
}

fn seconds(this: &time::OffsetDateTime) -> CelInt {
    CelInt::from(this.second() as i64)
}

fn minutes(this: &time::OffsetDateTime) -> CelInt {
    CelInt::from(this.minute() as i64)
}

fn hours(this: &time::OffsetDateTime) -> CelInt {
    CelInt::from(this.hour() as i64)
}

fn day_of_week(this: &time::OffsetDateTime) -> CelInt {
    CelInt::from(this.weekday().number_days_from_sunday() as i64)
}

fn date(this: &time::OffsetDateTime) -> CelInt {
    CelInt::from(this.day() as i64)
}

fn day_of_month(this: &time::OffsetDateTime) -> CelInt {
    CelInt::from(this.day() as i64 - 1)
}

fn day_of_year(this: &time::OffsetDateTime) -> CelInt {
    CelInt::from(this.ordinal() as i64 - 1)
}

fn month(this: &time::OffsetDateTime) -> CelInt {
    CelInt::from(u8::from(this.month()) as i64 - 1)
}

fn full_year(this: &time::OffsetDateTime) -> CelInt {
    CelInt::from(this.year() as i64)
}

/// Mirrors cel-go's `timeZone`: an IANA name, or a `[+-]HH:MM` offset when there is a colon.
fn in_time_zone(
    this: &Timestamp,
    tz: &CelString<'_>,
) -> Result<time::OffsetDateTime, ExecutionError> {
    let tz = tz.inner();
    let err = |e: &dyn std::fmt::Display| ExecutionError::function_error("timezone", e);
    let dt = this.inner().as_time();
    let Some((hours, minutes)) = tz.split_once(':') else {
        if tz.is_empty() || tz == "UTC" {
            return dt
                .checked_to_offset(UtcOffset::UTC)
                .ok_or_else(|| err(&"timestamp out of range"));
        }
        #[cfg(feature = "timezone")]
        {
            let zone = tzdb::tz_by_name(tz)
                .filter(|_| tzdb::normalize_name(tz) == Some(tz))
                .ok_or_else(|| err(&format!("unknown time zone {tz}")))?;
            let offset = zone
                .find_local_time_type(dt.unix_timestamp())
                .map_err(|e| err(&e))?
                .ut_offset();
            let offset = UtcOffset::from_whole_seconds(offset).map_err(|e| err(&e))?;
            return dt
                .checked_to_offset(offset)
                .ok_or_else(|| err(&"timestamp out of range"));
        }
        #[cfg(not(feature = "timezone"))]
        return Err(err(&format!(
            "named time zone support requires the `timezone` feature: {tz}"
        )));
    };
    let hr: i32 = hours.parse().map_err(|e| err(&e))?;
    let min: i32 = minutes.parse().map_err(|e| err(&e))?;
    if !(-23..=23).contains(&hr) {
        return Err(err(&format!(
            "timezone offset hours out of range [-23, 23]: {tz}"
        )));
    }
    if !(0..=59).contains(&min) {
        return Err(err(&format!(
            "timezone offset minutes out of range [0, 59]: {tz}"
        )));
    }
    let offset = if hours.starts_with('-') {
        hr * 60 - min
    } else {
        hr * 60 + min
    };
    let offset = UtcOffset::from_whole_seconds(offset * 60).map_err(|e| err(&e))?;
    dt.checked_to_offset(offset)
        .ok_or_else(|| err(&"timestamp out of range"))
}

/// Without a time zone the spec reads the fields in UTC, whatever offset the
/// timestamp was written with.
macro_rules! in_utc {
    ($($name:ident => $get:ident),* $(,)?) => {$(
        fn $name(this: &Timestamp) -> Result<CelInt, ExecutionError> {
            Ok($get(&this.inner().as_time()))
        }
    )*};
}

in_utc! {
    get_full_year => full_year,
    get_month => month,
    get_day_of_year => day_of_year,
    get_day_of_month => day_of_month,
    get_date => date,
    get_day_of_week => day_of_week,
    get_hours => hours,
    get_minutes => minutes,
    get_seconds => seconds,
    get_milliseconds => milliseconds,
}

macro_rules! with_time_zone {
    ($($name:ident => $get:ident),* $(,)?) => {$(
        fn $name(this: &Timestamp, tz: &CelString<'_>) -> Result<CelInt, ExecutionError> {
            Ok($get(&in_time_zone(this, tz)?))
        }
    )*};
}

with_time_zone! {
    get_full_year_tz => full_year,
    get_month_tz => month,
    get_day_of_year_tz => day_of_year,
    get_day_of_month_tz => day_of_month,
    get_date_tz => date,
    get_day_of_week_tz => day_of_week,
    get_hours_tz => hours,
    get_minutes_tz => minutes,
    get_seconds_tz => seconds,
    get_milliseconds_tz => milliseconds,
}

fn timestamp_from_string(this: &CelString<'_>) -> Result<Timestamp, ExecutionError> {
    let ts = this
        .inner()
        .parse::<DateTime>()
        .map_err(|e| ExecutionError::function_error("timestamp", e.to_string().as_str()))?;
    Ok(Timestamp::from(ts))
}

fn timestamp_from_timestamp(this: &Timestamp) -> Timestamp {
    this.clone()
}

fn timestamp_from_int(this: &CelInt) -> Result<Timestamp, ExecutionError> {
    DateTime::new(*this.inner(), 0)
        .ok()
        .map(Timestamp::from)
        .ok_or_else(|| ExecutionError::function_error("timestamp", "timestamp out of range"))
}

fn int_from_timestamp(this: &Timestamp) -> CelInt {
    CelInt::from(this.inner().seconds())
}

pub(crate) fn stdlib(env: &mut crate::Env) {
    env.add_type(super::TIMESTAMP_TYPE).expect("Must be unique");
    crate::add_overload!(env, fn timestamp_from_string: (CelString) -> Result<Timestamp>,
        name = "timestamp", id = "string_to_timestamp")
    .expect("Must be unique id");
    crate::add_overload!(env, fn timestamp_from_timestamp: (Timestamp) -> Timestamp,
        name = "timestamp", id = "timestamp_to_timestamp")
    .expect("Must be unique id");
    crate::add_overload!(env, fn timestamp_from_int: (CelInt) -> Result<Timestamp>,
        name = "timestamp", id = "int64_to_timestamp")
    .expect("Must be unique id");
    crate::add_overload!(env, fn int_from_timestamp: (Timestamp) -> CelInt,
        name = "int", id = "timestamp_to_int64")
    .expect("Must be unique id");
    crate::add_member_overload!(env, fn get_full_year: (Timestamp) -> Result<CelInt>,
        id = "timestamp_to_year")
    .expect("Must be unique id");
    crate::add_member_overload!(env, fn get_month: (Timestamp) -> Result<CelInt>,
        id = "timestamp_to_month")
    .expect("Must be unique id");
    crate::add_member_overload!(env, fn get_day_of_year: (Timestamp) -> Result<CelInt>,
        id = "timestamp_to_day_of_year")
    .expect("Must be unique id");
    crate::add_member_overload!(env, fn get_day_of_month: (Timestamp) -> Result<CelInt>,
        id = "timestamp_to_day_of_month")
    .expect("Must be unique id");
    crate::add_member_overload!(env, fn get_date: (Timestamp) -> Result<CelInt>,
        id = "timestamp_to_day_of_month_1_based")
    .expect("Must be unique id");
    crate::add_member_overload!(env, fn get_day_of_week: (Timestamp) -> Result<CelInt>,
        id = "timestamp_to_day_of_week")
    .expect("Must be unique id");
    crate::add_member_overload!(env, fn get_hours: (Timestamp) -> Result<CelInt>,
        id = "timestamp_to_hours")
    .expect("Must be unique id");
    crate::add_member_overload!(env, fn get_minutes: (Timestamp) -> Result<CelInt>,
        id = "timestamp_to_minutes")
    .expect("Must be unique id");
    crate::add_member_overload!(env, fn get_seconds: (Timestamp) -> Result<CelInt>,
        id = "timestamp_to_seconds")
    .expect("Must be unique id");
    crate::add_member_overload!(env, fn get_milliseconds: (Timestamp) -> Result<CelInt>,
        id = "timestamp_to_millis")
    .expect("Must be unique id");
    crate::add_member_overload!(env, fn get_full_year_tz: (Timestamp, CelString) -> Result<CelInt>,
        name = "getFullYear", id = "timestamp_to_year_with_tz")
    .expect("Must be unique id");
    crate::add_member_overload!(env, fn get_month_tz: (Timestamp, CelString) -> Result<CelInt>,
        name = "getMonth", id = "timestamp_to_month_with_tz")
    .expect("Must be unique id");
    crate::add_member_overload!(env, fn get_day_of_year_tz: (Timestamp, CelString) -> Result<CelInt>,
        name = "getDayOfYear", id = "timestamp_to_day_of_year_with_tz").expect("Must be unique id");
    crate::add_member_overload!(env, fn get_day_of_month_tz: (Timestamp, CelString) -> Result<CelInt>,
        name = "getDayOfMonth", id = "timestamp_to_day_of_month_with_tz").expect("Must be unique id");
    crate::add_member_overload!(env, fn get_date_tz: (Timestamp, CelString) -> Result<CelInt>,
        name = "getDate", id = "timestamp_to_day_of_month_1_based_with_tz")
    .expect("Must be unique id");
    crate::add_member_overload!(env, fn get_day_of_week_tz: (Timestamp, CelString) -> Result<CelInt>,
        name = "getDayOfWeek", id = "timestamp_to_day_of_week_with_tz").expect("Must be unique id");
    crate::add_member_overload!(env, fn get_hours_tz: (Timestamp, CelString) -> Result<CelInt>,
        name = "getHours", id = "timestamp_to_hours_with_tz")
    .expect("Must be unique id");
    crate::add_member_overload!(env, fn get_minutes_tz: (Timestamp, CelString) -> Result<CelInt>,
        name = "getMinutes", id = "timestamp_to_minutes_with_tz")
    .expect("Must be unique id");
    crate::add_member_overload!(env, fn get_seconds_tz: (Timestamp, CelString) -> Result<CelInt>,
        name = "getSeconds", id = "timestamp_to_seconds_tz")
    .expect("Must be unique id");
    crate::add_member_overload!(env, fn get_milliseconds_tz: (Timestamp, CelString) -> Result<CelInt>,
        name = "getMilliseconds", id = "timestamp_to_milliseconds_with_tz").expect("Must be unique id");
}

#[cfg(test)]
mod tests {
    use crate::{Context, Program};

    fn eval(expr: &str) -> Result<crate::Value, crate::ExecutionError> {
        Program::compile(expr).unwrap().execute(&Context::default())
    }

    #[test]
    fn test_timestamp_from_int_range() {
        assert_eq!(
            eval("timestamp(-62135596800) == timestamp('0001-01-01T00:00:00Z')"),
            Ok(true.into())
        );
        assert_eq!(
            eval("timestamp(253402300799) == timestamp('9999-12-31T23:59:59Z')"),
            Ok(true.into())
        );
        assert!(eval("timestamp(-62135596801)").is_err());
        assert!(eval("timestamp(253402300800)").is_err());
        assert!(eval("timestamp(9223372036854775807)").is_err());
    }

    #[test]
    fn timestamp_endpoints_keep_nanosecond_precision() {
        assert_eq!(
            eval("string(timestamp('9999-12-31T23:59:59.999999999Z'))"),
            Ok("9999-12-31T23:59:59.999999999Z".into())
        );
        assert_eq!(
            eval("timestamp('0001-01-01T00:00:00Z') + duration('315537897599s999999999ns') == timestamp('9999-12-31T23:59:59.999999999Z')"),
            Ok(true.into())
        );
        assert!(eval("timestamp('9999-12-31T23:59:59.999999999Z') + duration('1ns')").is_err());
        assert!(eval("timestamp('0001-01-01T00:00:00Z') - duration('1ns')").is_err());
    }

    #[test]
    fn timestamp_accessors_cross_cel_year_boundaries_in_fixed_offsets() {
        assert_eq!(
            eval("timestamp('9999-12-31T23:59:59.999999999Z').getFullYear('+01:00')"),
            Ok(10000.into())
        );
        assert_eq!(
            eval("timestamp('0001-01-01T00:00:00Z').getFullYear('-01:00')"),
            Ok(0.into())
        );
    }

    #[cfg(feature = "timezone")]
    #[test]
    fn timestamp_named_zone_observes_dst_and_rejects_unknown_zone() {
        assert_eq!(
            eval("timestamp('2024-03-10T06:59:59Z').getHours('America/New_York')"),
            Ok(1.into())
        );
        assert_eq!(
            eval("timestamp('2024-03-10T07:00:00Z').getHours('America/New_York')"),
            Ok(3.into())
        );
        assert!(eval("timestamp(0).getHours('Mars/Base')").is_err());
        assert!(eval("timestamp(0).getHours('america/new_york')").is_err());
    }

    #[cfg(not(feature = "timezone"))]
    #[test]
    fn timestamp_without_timezone_feature_keeps_utc_and_fixed_offsets() {
        assert_eq!(eval("timestamp(0).getHours('')"), Ok(0.into()));
        assert_eq!(eval("timestamp(0).getHours('+01:00')"), Ok(1.into()));
        assert!(eval("timestamp(0).getHours('America/New_York')").is_err());
    }

    #[cfg(feature = "timezone")]
    #[test]
    fn timestamp_named_zones_include_recent_iana_names() {
        assert_eq!(
            eval("timestamp('2026-01-15T12:00:00Z').getHours('America/Ciudad_Juarez')"),
            Ok(5.into())
        );
        assert_eq!(
            eval("timestamp('2026-01-15T12:00:00Z').getHours('America/Coyhaique')"),
            Ok(9.into())
        );
        assert!(eval("timestamp(0).getHours('Factory')").is_ok());
    }

    #[cfg(feature = "timezone")]
    #[test]
    fn timestamp_named_zone_extrapolates_future_dst() {
        assert_eq!(
            eval("timestamp('9999-01-15T12:00:00Z').getHours('America/New_York')"),
            Ok(7.into())
        );
        assert_eq!(
            eval("timestamp('9999-07-15T12:00:00Z').getHours('America/New_York')"),
            Ok(8.into())
        );
    }

    #[cfg(feature = "timezone")]
    #[test]
    fn bundled_time_zones_support_cel_timestamp_endpoints() {
        use super::{in_time_zone, Timestamp};
        use crate::common::types::CelString;

        for &name in tzdb::TZ_NAMES {
            for seconds in [-62_135_596_800, 253_402_300_799] {
                let timestamp = Timestamp::from(crate::Timestamp::new(seconds, 0).unwrap());
                assert!(
                    in_time_zone(&timestamp, &CelString::from(name)).is_ok(),
                    "{name} at {seconds}"
                );
            }
        }
    }

    #[test]
    fn leap_second_preserves_fraction_and_arithmetic() {
        assert_eq!(
            eval("string(timestamp('1998-12-31T23:59:60.25-05:00'))"),
            Ok("1999-01-01T05:00:00.25Z".into())
        );
        assert_eq!(
            eval("timestamp('1998-12-31T23:59:60.25Z') + duration('0.75s') == timestamp('1999-01-01T00:00:01Z')"),
            Ok(true.into())
        );
        assert_eq!(
            eval("timestamp('1998-12-31T23:59:60.25Z') - timestamp('1998-12-31T23:59:59.5Z') == duration('0.75s')"),
            Ok(true.into())
        );
    }

    #[test]
    fn test_int_from_timestamp() {
        assert_eq!(
            eval("int(timestamp('2009-02-13T23:31:30Z'))"),
            Ok(1234567890.into())
        );
        assert_eq!(eval("int(timestamp(-1))"), Ok((-1).into()));
        // Floors like cel-go's time.Unix(), not truncation toward zero.
        assert_eq!(
            eval("int(timestamp('1969-12-31T23:59:59.500Z'))"),
            Ok((-1).into())
        );
    }

    #[test]
    fn test_add_duration_timestamp() {
        assert_eq!(
            eval("duration('1s') + timestamp(0) == timestamp(1)"),
            Ok(true.into())
        );
        assert!(matches!(
            eval("duration('1s') + timestamp('9999-12-31T23:59:59Z')"),
            Err(crate::ExecutionError::Overflow(
                "add",
                crate::Value::Duration(_),
                crate::Value::Timestamp(_)
            ))
        ));
    }
}
