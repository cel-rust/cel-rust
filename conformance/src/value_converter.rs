//! Value conversion from proto to CEL values.
//!
//! This is a simplified version for the conformance test suite.
//! Many proto types (Struct, Enum, Any messages) are not supported by the
//! current cel crate and will cause test failures.

use cel::objects::Value as CelValue;
use prost::Message;
use prost_types::Any;
use std::collections::HashMap;
use std::sync::Arc;

use crate::proto::cel::expr::Value as ProtoValue;

/// Converts a CEL spec protobuf Value to a cel-rust Value
pub(super) fn proto_value_to_cel_value(
    proto_value: &ProtoValue,
) -> Result<CelValue, ConversionError> {
    use cel::objects::{Key, Map, Value::*};

    match proto_value.kind.as_ref() {
        Some(crate::proto::cel::expr::value::Kind::NullValue(_)) => Ok(Null),
        Some(crate::proto::cel::expr::value::Kind::BoolValue(v)) => Ok(Bool(*v)),
        Some(crate::proto::cel::expr::value::Kind::Int64Value(v)) => Ok(Int(*v)),
        Some(crate::proto::cel::expr::value::Kind::Uint64Value(v)) => Ok(UInt(*v)),
        Some(crate::proto::cel::expr::value::Kind::DoubleValue(v)) => Ok(Float(*v)),
        Some(crate::proto::cel::expr::value::Kind::StringValue(v)) => {
            Ok(String(Arc::new(v.clone())))
        }
        Some(crate::proto::cel::expr::value::Kind::BytesValue(v)) => {
            Ok(Bytes(Arc::new(v.to_vec())))
        }
        Some(crate::proto::cel::expr::value::Kind::ListValue(list)) => {
            let mut values = Vec::new();
            for item in &list.values {
                values.push(proto_value_to_cel_value(item)?);
            }
            Ok(List(Arc::new(values)))
        }
        Some(crate::proto::cel::expr::value::Kind::MapValue(map)) => {
            let mut entries = HashMap::new();
            for entry in &map.entries {
                let key_proto = entry.key.as_ref().ok_or(ConversionError::MissingKey)?;
                let key_cel = proto_value_to_cel_value(key_proto)?;
                let value = proto_value_to_cel_value(
                    entry.value.as_ref().ok_or(ConversionError::MissingValue)?,
                )?;

                // Convert key to Key enum
                let key = match key_cel {
                    Int(i) => Key::Int(i),
                    UInt(u) => Key::Uint(u),
                    String(s) => Key::String(s),
                    Bool(b) => Key::Bool(b),
                    _ => return Err(ConversionError::UnsupportedKeyType),
                };
                entries.insert(key, value);
            }
            Ok(Map(Map {
                map: Arc::new(entries),
            }))
        }
        Some(crate::proto::cel::expr::value::Kind::EnumValue(enum_val)) => {
            // Enum type not supported in current cel crate - return as Int
            // Tests expecting Enum type will fail
            Ok(Int(enum_val.value as i64))
        }
        Some(crate::proto::cel::expr::value::Kind::ObjectValue(any)) => match type_name(any) {
            // The well-known time types are CEL values of their own.
            "google.protobuf.Duration" => duration_value(decode(any)?),
            "google.protobuf.Timestamp" => timestamp_value(decode(any)?),
            _ => {
                let _decoded = convert_any_to_cel_value(any)?;
                Err(ConversionError::Unsupported(format!(
                    "TODO: native support for protobuf messages is not supported yet (type_url: {})",
                    any.type_url
                )))
            }
        },
        Some(crate::proto::cel::expr::value::Kind::TypeValue(v)) => {
            // TypeValue is a string representing a type name
            Ok(String(Arc::new(v.clone())))
        }
        None => Err(ConversionError::EmptyValue),
    }
}

/// The `google.protobuf.Duration` `duration` as a CEL `duration`: its `nanos`
/// have the sign of its `seconds`, or are the whole duration.
fn duration_value(duration: prost_types::Duration) -> Result<CelValue, ConversionError> {
    if !(-315_576_000_000..=315_576_000_000).contains(&duration.seconds)
        || !(-999_999_999..=999_999_999).contains(&duration.nanos)
        || (duration.seconds > 0 && duration.nanos < 0)
        || (duration.seconds < 0 && duration.nanos > 0)
    {
        return Err(ConversionError::Unsupported(format!(
            "duration {duration:?}"
        )));
    }
    Ok(CelValue::Duration(time::Duration::new(
        duration.seconds,
        duration.nanos,
    )))
}

/// The `google.protobuf.Timestamp` `timestamp` as a CEL `timestamp`, in UTC.
fn timestamp_value(timestamp: prost_types::Timestamp) -> Result<CelValue, ConversionError> {
    if !(-62_135_596_800..=253_402_300_799).contains(&timestamp.seconds)
        || !(0..=999_999_999).contains(&timestamp.nanos)
    {
        return Err(ConversionError::Unsupported(format!(
            "timestamp {timestamp:?}"
        )));
    }
    let nanos = i128::from(timestamp.seconds) * 1_000_000_000 + i128::from(timestamp.nanos);
    time::OffsetDateTime::from_unix_timestamp_nanos(nanos)
        .ok()
        .map(|utc| CelValue::Timestamp(utc.into()))
        .ok_or_else(|| ConversionError::Unsupported(format!("timestamp {timestamp:?}")))
}

/// The name of the message type `any` holds: its `type_url` past the last `/`.
fn type_name(any: &Any) -> &str {
    any.type_url.rsplit('/').next().unwrap_or(&any.type_url)
}

/// The `M` message `any` holds.
fn decode<M: Message + Default>(any: &Any) -> Result<M, ConversionError> {
    M::decode(&any.value[..]).map_err(|e| {
        ConversionError::Unsupported(format!("Failed decoding {}: {}", type_name(any), e))
    })
}

/// Converts a google.protobuf.Any message to a decoded protobuf message.
///
/// This helper is intentionally kept for future native protobuf-message support in CEL values.
pub(super) fn convert_any_to_cel_value(any: &Any) -> Result<Box<dyn Message>, ConversionError> {
    let type_name = type_name(any);

    macro_rules! decode_message {
        ($ty:ty) => {
            decode::<$ty>(any)
        };
    }

    match type_name {
        "google.protobuf.BoolValue" => Ok(Box::new(decode_message!(BoolValueWkt)?)),
        "google.protobuf.BytesValue" => Ok(Box::new(decode_message!(BytesValueWkt)?)),
        "google.protobuf.DoubleValue" => Ok(Box::new(decode_message!(DoubleValueWkt)?)),
        "google.protobuf.FloatValue" => Ok(Box::new(decode_message!(FloatValueWkt)?)),
        "google.protobuf.Int32Value" => Ok(Box::new(decode_message!(Int32ValueWkt)?)),
        "google.protobuf.Int64Value" => Ok(Box::new(decode_message!(Int64ValueWkt)?)),
        "google.protobuf.StringValue" => Ok(Box::new(decode_message!(StringValueWkt)?)),
        "google.protobuf.UInt32Value" => Ok(Box::new(decode_message!(UInt32ValueWkt)?)),
        "google.protobuf.UInt64Value" => Ok(Box::new(decode_message!(UInt64ValueWkt)?)),
        "google.protobuf.Duration" => Ok(Box::new(decode_message!(prost_types::Duration)?)),
        "google.protobuf.Timestamp" => Ok(Box::new(decode_message!(prost_types::Timestamp)?)),
        "google.protobuf.ListValue" => Ok(Box::new(decode_message!(prost_types::ListValue)?)),
        "google.protobuf.Struct" => Ok(Box::new(decode_message!(prost_types::Struct)?)),
        "google.protobuf.Value" => Ok(Box::new(decode_message!(prost_types::Value)?)),
        "google.protobuf.Any" => {
            let inner_any = decode_message!(Any)?;
            convert_any_to_cel_value(&inner_any)
        }
        "cel.expr.conformance.proto2.TestAllTypes" => {
            let msg = decode_message!(crate::proto::cel::expr::conformance::proto2::TestAllTypes)?;
            Ok(Box::new(msg))
        }
        "cel.expr.conformance.proto2.NestedTestAllTypes" => {
            let msg =
                decode_message!(crate::proto::cel::expr::conformance::proto2::NestedTestAllTypes)?;
            Ok(Box::new(msg))
        }
        "cel.expr.conformance.proto2.TestAllTypes.NestedMessage" => {
            let msg = decode_message!(
                crate::proto::cel::expr::conformance::proto2::test_all_types::NestedMessage
            )?;
            Ok(Box::new(msg))
        }
        "cel.expr.conformance.proto3.TestAllTypes" => {
            let msg = decode_message!(crate::proto::cel::expr::conformance::proto3::TestAllTypes)?;
            Ok(Box::new(msg))
        }
        "cel.expr.conformance.proto3.NestedTestAllTypes" => {
            let msg =
                decode_message!(crate::proto::cel::expr::conformance::proto3::NestedTestAllTypes)?;
            Ok(Box::new(msg))
        }
        "cel.expr.conformance.proto3.TestAllTypes.NestedMessage" => {
            let msg = decode_message!(
                crate::proto::cel::expr::conformance::proto3::test_all_types::NestedMessage
            )?;
            Ok(Box::new(msg))
        }
        _ => Err(ConversionError::Unsupported(format!(
            "proto message type: {}",
            type_name
        ))),
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ConversionError {
    #[error("Missing key in map entry")]
    MissingKey,
    #[error("Missing value in map entry")]
    MissingValue,
    #[error("Unsupported key type for map")]
    UnsupportedKeyType,
    #[error("Unsupported value type: {0}")]
    Unsupported(String),
    #[error("Empty value")]
    EmptyValue,
}

#[derive(Clone, PartialEq, ::prost::Message)]
struct BoolValueWkt {
    #[prost(bool, tag = "1")]
    value: bool,
}

#[derive(Clone, PartialEq, ::prost::Message)]
struct BytesValueWkt {
    #[prost(bytes = "vec", tag = "1")]
    value: Vec<u8>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
struct DoubleValueWkt {
    #[prost(double, tag = "1")]
    value: f64,
}

#[derive(Clone, PartialEq, ::prost::Message)]
struct FloatValueWkt {
    #[prost(float, tag = "1")]
    value: f32,
}

#[derive(Clone, PartialEq, ::prost::Message)]
struct Int32ValueWkt {
    #[prost(int32, tag = "1")]
    value: i32,
}

#[derive(Clone, PartialEq, ::prost::Message)]
struct Int64ValueWkt {
    #[prost(int64, tag = "1")]
    value: i64,
}

#[derive(Clone, PartialEq, ::prost::Message)]
struct StringValueWkt {
    #[prost(string, tag = "1")]
    value: String,
}

#[derive(Clone, PartialEq, ::prost::Message)]
struct UInt32ValueWkt {
    #[prost(uint32, tag = "1")]
    value: u32,
}

#[derive(Clone, PartialEq, ::prost::Message)]
struct UInt64ValueWkt {
    #[prost(uint64, tag = "1")]
    value: u64,
}

#[cfg(test)]
mod tests {
    use super::{duration_value, timestamp_value};
    use cel::objects::Value;

    #[test]
    fn a_duration_takes_the_sign_of_its_seconds_and_nanos() {
        for (seconds, nanos, expected) in [
            (1, 500_000_000, time::Duration::milliseconds(1_500)),
            (-1, -500_000_000, time::Duration::milliseconds(-1_500)),
            (0, -1, time::Duration::nanoseconds(-1)),
            (
                -315_576_000_000,
                -999_999_999,
                time::Duration::seconds(-315_576_000_000)
                    - time::Duration::nanoseconds(999_999_999),
            ),
        ] {
            let duration = prost_types::Duration { seconds, nanos };
            assert!(
                matches!(duration_value(duration), Ok(Value::Duration(d)) if d == expected),
                "{seconds}s {nanos}ns"
            );
        }
    }

    #[test]
    fn a_timestamp_is_in_utc_and_needs_positive_nanos() {
        let timestamp = prost_types::Timestamp {
            seconds: 253_402_300_799,
            nanos: 999_999_999,
        };
        let expected: cel::datetime::Timestamp = "9999-12-31T23:59:59.999999999Z".parse().unwrap();
        assert!(matches!(timestamp_value(timestamp), Ok(Value::Timestamp(t)) if t == expected));

        let timestamp = prost_types::Timestamp {
            seconds: 0,
            nanos: -1,
        };
        assert!(timestamp_value(timestamp).is_err());
    }

    #[test]
    fn invalid_protobuf_time_values_are_rejected() {
        for (seconds, nanos) in [
            (315_576_000_001, 0),
            (-315_576_000_001, 0),
            (0, 1_000_000_000),
            (1, -1),
            (-1, 1),
        ] {
            assert!(
                duration_value(prost_types::Duration { seconds, nanos }).is_err(),
                "{seconds}s {nanos}ns"
            );
        }
        for (seconds, nanos) in [
            (-62_135_596_801, 0),
            (253_402_300_800, 0),
            (0, -1),
            (0, 1_000_000_000),
        ] {
            assert!(
                timestamp_value(prost_types::Timestamp { seconds, nanos }).is_err(),
                "{seconds}s {nanos}ns"
            );
        }
    }
}
