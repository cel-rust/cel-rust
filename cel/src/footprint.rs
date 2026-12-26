//! Estimates of the memory that values take, for the
//! [allocation budget](crate::RuntimeOptions::with_max_allocated_bytes).
//!
//! They add up the bytes asked of the allocator: what the allocator adds to
//! them isn't known, and what a hash map or a growing list has to spare isn't
//! counted. A number, or any other value that fits in [`SMALL`], counts for
//! nothing by itself, but for the room any element takes in a list or a map:
//! [`LIST_SLOT`] and [`MAP_SLOT`].

use crate::common::types::{CelList, CelMap, CelMapKey, CelString, CelStruct, CelType};
use crate::common::value::{BuiltinRef, Val};
use crate::objects::{Key, OptionalValue};
use crate::{ExecutionError, Value};

/// How large a value can be to count for nothing by itself: as much as a number,
/// a timestamp or a duration.
const SMALL: u64 = 16;

/// What a boxed value takes, but for what it holds: the pointer to it, and the
/// box itself, if it's a [`SMALL`] one.
const BOXED: u64 = size_of::<Box<dyn Val>>() as u64 + SMALL;

/// What an element of a list takes, but for what it holds.
pub(crate) const LIST_SLOT: u64 = BOXED;

/// What an entry of a map takes, but for what its key and value hold.
pub(crate) const MAP_SLOT: u64 = size_of::<CelMapKey>() as u64 + BOXED;

/// Whether to count the bytes that a string, or bytes, only borrow.
#[derive(Clone, Copy, PartialEq)]
enum Borrowed {
    Counted,
    Skipped,
}

/// A list of `len` elements, but for what these hold.
pub(crate) fn of_list(len: usize) -> u64 {
    LIST_SLOT
        .saturating_mul(len as u64)
        .saturating_add(size_of::<CelList>() as u64)
}

/// An element of a list that is a string of `len` bytes.
pub(crate) fn of_string_element(len: usize) -> u64 {
    LIST_SLOT + (size_of::<CelString>() + len) as u64
}

/// A map of `len` entries, but for what these hold.
pub(crate) fn of_map(len: usize) -> u64 {
    MAP_SLOT
        .saturating_mul(len as u64)
        .saturating_add(size_of::<CelMap>() as u64)
}

/// What [`Val::clone_as_boxed`] allocates to copy `val`. A string that borrows
/// its bytes is copied without them.
///
/// Of a value that isn't one of this crate's, only the Rust type's own size is
/// known.
pub(crate) fn of_copy(val: &dyn Val) -> u64 {
    measure(val, Borrowed::Skipped)
}

/// What it takes to make a [`Value`] of `val`, which borrows nothing.
pub(crate) fn of_conversion(val: &dyn Val) -> u64 {
    measure(val, Borrowed::Counted)
}

/// What `lhs + rhs` allocates, when that's known from the operands: `None` when
/// only the sum itself can tell, as for a type of the application's own.
pub(crate) fn of_sum(lhs: &dyn Val, rhs: &dyn Val) -> Option<u64> {
    match (lhs.as_builtin(), rhs.as_builtin()) {
        // These are copied whole, borrowed or not.
        (BuiltinRef::String(_), BuiltinRef::String(_))
        | (BuiltinRef::Bytes(_), BuiltinRef::Bytes(_)) => {
            Some(of_conversion(lhs) + of_conversion(rhs))
        }
        (BuiltinRef::List(_), BuiltinRef::List(_)) => Some(of_copy(lhs) + of_copy(rhs)),
        _ => None,
    }
}

/// The copies of values that `error` holds, and of names.
#[allow(deprecated)] // functions of the application's own may still return these
pub(crate) fn of_error(error: &ExecutionError) -> u64 {
    match error {
        ExecutionError::UnsupportedTargetType { target: value }
        | ExecutionError::UnsupportedKeyType(value)
        | ExecutionError::UnsupportedUnaryOperator(_, value)
        | ExecutionError::UnsupportedMapIndex(value)
        | ExecutionError::UnsupportedListIndex(value)
        | ExecutionError::DivisionByZero(value)
        | ExecutionError::RemainderByZero(value)
        | ExecutionError::IndexOutOfBounds(value)
        | ExecutionError::DuplicateKey(value) => of_value(value),
        ExecutionError::ValuesNotComparable(lhs, rhs)
        | ExecutionError::UnsupportedBinaryOperator(_, lhs, rhs)
        | ExecutionError::UnsupportedIndex(lhs, rhs)
        | ExecutionError::Overflow(_, lhs, rhs) => of_value(lhs) + of_value(rhs),
        ExecutionError::NotSupportedAsMethod { method, target } => {
            method.len() as u64 + of_value(target)
        }
        ExecutionError::NoSuchKey(name) | ExecutionError::UndeclaredReference(name) => {
            name.len() as u64
        }
        ExecutionError::FunctionError { function, message } => {
            (function.len() + message.len()) as u64
        }
        ExecutionError::UnexpectedType { got, want } => (got.len() + want.len()) as u64,
        ExecutionError::NoSuchOverload(overload) => overload.names_len() as u64,
        ExecutionError::InternalError(message) => message.len() as u64,
        // Part of an expression, which isn't measured, or nothing. Every variant is
        // listed for a new one not to go unaccounted for.
        ExecutionError::UnsupportedFunctionCallIdentifierType(_)
        | ExecutionError::UnsupportedFieldsConstruction(_)
        | ExecutionError::InvalidArgumentCount { .. }
        | ExecutionError::MissingArgumentOrTarget
        | ExecutionError::Interrupted
        | ExecutionError::IterationBudgetExceeded { .. }
        | ExecutionError::AllocationBudgetExceeded { .. } => 0,
    }
}

fn measure(val: &dyn Val, borrowed: Borrowed) -> u64 {
    let own = size_of_val(val) as u64;
    let bytes = |len: usize, is_borrowed: bool| match borrowed {
        Borrowed::Skipped if is_borrowed => 0,
        _ => len as u64,
    };
    match val.as_builtin() {
        BuiltinRef::String(s) => own + bytes(s.len(), s.as_borrowed().is_some()),
        BuiltinRef::Bytes(b) => own + bytes(b.len(), b.as_borrowed().is_some()),
        BuiltinRef::List(list) => list.iter().fold(own, |sum, element| {
            sum + LIST_SLOT + measure(element.as_ref(), borrowed)
        }),
        BuiltinRef::Map(map) => map.iter().fold(own, |sum, (key, value)| {
            sum + MAP_SLOT + measure(key.inner(), borrowed) + measure(value.as_ref(), borrowed)
        }),
        BuiltinRef::Optional(optional) => match optional.option() {
            Some(value) => own + BOXED + measure(value, borrowed),
            None => own,
        },
        BuiltinRef::Struct(s) => own + of_fields(s, borrowed),
        BuiltinRef::Other => match val.downcast_ref::<CelType>() {
            Some(t) => own + bytes(t.name().len(), t.has_static_name()),
            None if own <= SMALL => 0,
            None => own,
        },
    }
}

/// A field called `name` of a struct, but for what its value holds.
pub(crate) fn of_field(name: &str) -> u64 {
    (size_of::<String>() + name.len()) as u64 + BOXED
}

fn of_fields(s: &CelStruct<'_>, borrowed: Borrowed) -> u64 {
    s.fields()
        .fold(s.name().len() as u64, |sum, (name, value)| {
            sum + of_field(name) + measure(value, borrowed)
        })
}

fn of_value(value: &Value) -> u64 {
    match value {
        Value::String(s) => (size_of::<String>() + s.len()) as u64,
        Value::Bytes(b) => (size_of::<Vec<u8>>() + b.len()) as u64,
        Value::List(list) => list.iter().map(|v| LIST_SLOT + of_value(v)).sum(),
        Value::Map(map) => map
            .map
            .iter()
            .map(|(key, value)| {
                let key = match key {
                    Key::String(s) => s.len() as u64,
                    _ => 0,
                };
                MAP_SLOT + key + of_value(value)
            })
            .sum(),
        Value::Struct(s) => of_copy(s.as_ref()),
        Value::Opaque(opaque) => opaque
            .downcast_ref::<OptionalValue>()
            .and_then(OptionalValue::value)
            .map_or(0, of_value),
        _ => 0,
    }
}
