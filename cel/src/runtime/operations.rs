//! What the interpreter does to values that takes time or memory in proportion
//! to their size, as operations of [`Limits`]: the interpreter says what it does,
//! and what bounds the evaluation is seen to here.

use super::Limits;
use crate::common::traits::Indexer;
use crate::common::types::list::for_each_element;
use crate::common::types::map::for_each_entry;
use crate::common::types::optional::{unwrap_optional, Unwrapped};
use crate::common::types::{
    CelList, CelMap, CelMapKey, CelOptional, MutableList, MutableMap, Type,
};
use crate::common::value::{BuiltinRef, CowVal, Val};
use crate::{ExecutionError, ResolveResult, StructType, Value};
use std::collections::BTreeMap;

impl<'a> Limits<'a> {
    /// `value`, copied if it's borrowed, polling ahead of the copy unless it is
    /// fixed-size. An owned `value` is moved, at no cost to poll for.
    #[inline(always)]
    pub(crate) fn own<'v>(
        self,
        value: CowVal<'_, 'v>,
    ) -> Result<Box<dyn Val + 'v>, ExecutionError> {
        if value.is_borrowed() {
            self.poll_val(&value)?;
        }
        Ok(value.into_owned())
    }

    /// [`own`](Self::own)s `value` for an iteration of a comprehension to bind it
    /// to a variable. The iteration polls once, whatever it binds: see
    /// [`tick`](Self::tick).
    #[inline(always)]
    pub(crate) fn bind<'v>(
        self,
        value: CowVal<'_, 'v>,
    ) -> Result<Box<dyn Val + 'v>, ExecutionError> {
        Ok(value.into_owned())
    }

    /// `optional.of(value)`.
    pub(crate) fn optional<'b, 'v>(
        self,
        value: CowVal<'_, 'v>,
    ) -> Result<CowVal<'b, 'v>, ExecutionError> {
        Ok(CowVal::owned(CelOptional::of(self.own(value)?)))
    }

    /// The result of the arithmetic operator `name`, owned: its operands may not
    /// outlive it. `operator` returns `None` when `lhs` doesn't support it, which
    /// is an error that holds a copy of the operands.
    ///
    /// Of these, only `+` takes time in proportion to its operands: the caller
    /// [polls](Self::poll_pair) ahead of it.
    #[inline(always)]
    pub(crate) fn operate<'b, 'r, 'v: 'b>(
        self,
        name: &'static str,
        lhs: &'b CowVal<'_, 'v>,
        rhs: &'b CowVal<'_, 'v>,
        operator: impl FnOnce(
            &'b (dyn Val + 'v),
            &'b (dyn Val + 'v),
        ) -> Option<Result<CowVal<'b, 'v>, ExecutionError>>,
    ) -> Result<CowVal<'r, 'v>, ExecutionError> {
        let (lhs, rhs) = (lhs.as_ref(), rhs.as_ref());
        match operator(lhs, rhs) {
            Some(result) => Ok(CowVal::Owned(result?.into_owned())),
            None => Err(ExecutionError::unsupported_binary_operator(name, lhs, rhs)),
        }
    }

    /// What `container` has at `key`: lent, or made for the occasion.
    #[inline(always)]
    pub(crate) fn look_up<'b, 'v>(
        self,
        container: &'b (dyn Indexer + 'v),
        key: &dyn Val,
    ) -> Result<CowVal<'b, 'v>, ExecutionError> {
        container.get(key)
    }

    /// Indexes `value` with `idx`: a borrowed container hands out a borrow of
    /// the element, an owned one moves the element out. `missing` is given `value`
    /// and returns the error when it cannot be indexed at all.
    ///
    /// A lookup that fails for want of a matching overload (say, a list indexed
    /// with a string) reports `function` applied to the types of `value` and `idx`.
    /// That error is only built when there is one.
    ///
    /// Only the built-in containers are known to be able to give up their
    /// elements; any other owned value is indexed in place and the element is
    /// copied out, so a `Val` need only implement [`Val::as_indexer`].
    pub(crate) fn index<'b, 'v>(
        self,
        value: CowVal<'b, 'v>,
        idx: &dyn Val,
        function: &str,
        missing: impl FnOnce(&dyn Val) -> ExecutionError,
    ) -> Result<CowVal<'b, 'v>, ExecutionError> {
        let overload = |value_type: &Type| {
            ExecutionError::no_such_overload(
                function,
                vec![
                    value_type.name().to_owned(),
                    idx.get_type().name().to_owned(),
                ],
            )
        };
        match value {
            CowVal::Borrowed(v) => self
                .look_up(v.as_indexer().ok_or_else(|| missing(v))?, idx)
                .map_err(|error| error.with_lazy_overload_context(|| overload(v.get_type()))),
            CowVal::Owned(b) => {
                let indexer = b.as_indexer().ok_or_else(|| missing(b.as_ref()))?;
                if matches!(b.as_builtin(), BuiltinRef::Other) {
                    let element = self.look_up(indexer, idx).map_err(|error| {
                        error.with_lazy_overload_context(|| overload(b.get_type()))
                    })?;
                    return Ok(CowVal::Owned(self.bind(element)?));
                }
                // `b` is consumed below: keep what an error would need to say about it
                let value_type = b.get_type().to_owned();
                b.into_indexer()
                    .ok_or_else(|| overload(&value_type))?
                    .steal(idx)
                    .map(CowVal::Owned)
                    .map_err(|error| error.with_lazy_overload_context(|| overload(&value_type)))
            }
        }
    }

    /// The [`Value`] of `value`: a copy, even when it's owned.
    #[inline(always)]
    pub(crate) fn to_value(self, value: &CowVal<'_, '_>) -> ResolveResult {
        value.as_ref().try_into()
    }

    /// The list of the [`Value`]s of `values`, polling ahead of each.
    pub(crate) fn to_values<'b, 'v: 'b>(
        self,
        values: impl ExactSizeIterator<Item = Result<CowVal<'b, 'v>, ExecutionError>>,
    ) -> ResolveResult {
        let mut list = Vec::with_capacity(values.len());
        for value in values {
            let value = value?;
            self.poll_val(&value)?;
            list.push(self.to_value(&value)?);
        }
        Ok(Value::List(list.into()))
    }

    /// The list literal of `len` elements, to be added one by one.
    #[inline(always)]
    pub(crate) fn list<'v>(self, len: usize) -> Result<ListBuilder<'a, 'v>, ExecutionError> {
        Ok(ListBuilder {
            limits: self,
            list: Vec::with_capacity(len),
        })
    }

    /// The map literal of `len` entries, to be added one by one. An entry whose
    /// key is already there replaces it, unless `unique_keys` makes it an error.
    #[inline(always)]
    pub(crate) fn map<'v>(
        self,
        len: usize,
        unique_keys: bool,
    ) -> Result<MapBuilder<'a, 'v>, ExecutionError> {
        Ok(MapBuilder {
            limits: self,
            map: MutableMap::with_capacity(len),
            unique_keys,
        })
    }

    /// The list that a comprehension over `range` accumulates.
    pub(crate) fn accumulated_list<'v>(self, range: &dyn Val) -> AccumulatedList<'a, 'v> {
        AccumulatedList {
            limits: self,
            list: MutableList::with_capacity(size_of_range(range)),
        }
    }

    /// The map that a comprehension over `range` accumulates.
    pub(crate) fn accumulated_map<'v>(self, range: &dyn Val) -> AccumulatedMap<'a, 'v> {
        AccumulatedMap {
            limits: self,
            map: MutableMap::with_capacity(size_of_range(range)),
        }
    }

    /// The struct literal of type `struct_type`, whose fields are to be set one by
    /// one.
    pub(crate) fn new_struct<'b, 'v>(
        self,
        struct_type: &'b dyn StructType,
    ) -> StructBuilder<'a, 'b, 'v> {
        StructBuilder {
            limits: self,
            struct_type,
            fields: BTreeMap::new(),
        }
    }
}

/// How many elements a list accumulated over `range` is expected to have.
fn size_of_range(range: &dyn Val) -> usize {
    range
        .as_sizer()
        .map(|s| *s.size().inner() as usize)
        .unwrap_or(0)
}

/// A list literal being evaluated: see [`Limits::list`].
pub(crate) struct ListBuilder<'a, 'v> {
    limits: Limits<'a>,
    list: Vec<Box<dyn Val + 'v>>,
}

impl<'v> ListBuilder<'_, 'v> {
    /// Adds `element`, polling ahead of it.
    #[inline(always)]
    pub(crate) fn push(&mut self, element: CowVal<'_, 'v>) -> Result<(), ExecutionError> {
        self.limits.poll_val(&element)?;
        self.push_polled(element)
    }

    /// Adds the value that `element` holds, if it's an optional: nothing if it
    /// holds none.
    pub(crate) fn push_optional(&mut self, element: CowVal<'_, 'v>) -> Result<(), ExecutionError> {
        self.limits.poll_val(&element)?;
        match held(element) {
            Some(element) => self.push_polled(element),
            None => Ok(()),
        }
    }

    #[inline(always)]
    fn push_polled(&mut self, element: CowVal<'_, 'v>) -> Result<(), ExecutionError> {
        self.list.push(self.limits.bind(element)?);
        Ok(())
    }

    pub(crate) fn finish<'b>(self) -> CowVal<'b, 'v> {
        CowVal::owned(CelList::from(self.list))
    }
}

/// A map literal being evaluated: see [`Limits::map`].
pub(crate) struct MapBuilder<'a, 'v> {
    limits: Limits<'a>,
    map: MutableMap<'v>,
    unique_keys: bool,
}

impl<'v> MapBuilder<'_, 'v> {
    /// `key` as the key of an entry, polling ahead of copying and hashing it.
    #[inline(always)]
    pub(crate) fn key(&self, key: CowVal<'_, 'v>) -> Result<CelMapKey<'v>, ExecutionError> {
        self.limits.poll_val(&key)?;
        key.try_into()
    }

    /// Adds `value` at `key`, polling ahead of it.
    #[inline(always)]
    pub(crate) fn insert(
        &mut self,
        key: CelMapKey<'v>,
        value: CowVal<'_, 'v>,
    ) -> Result<(), ExecutionError> {
        self.limits.poll_val(&value)?;
        self.insert_polled(key, value)
    }

    /// Adds the value that `value` holds at `key`, if it's an optional: nothing,
    /// not even the key, if it holds none.
    pub(crate) fn insert_optional(
        &mut self,
        key: CelMapKey<'v>,
        value: CowVal<'_, 'v>,
    ) -> Result<(), ExecutionError> {
        self.limits.poll_val(&value)?;
        match held(value) {
            Some(value) => self.insert_polled(key, value),
            None => Ok(()),
        }
    }

    #[inline(always)]
    fn insert_polled(
        &mut self,
        key: CelMapKey<'v>,
        value: CowVal<'_, 'v>,
    ) -> Result<(), ExecutionError> {
        if self.unique_keys {
            self.map.check_absent(&key)?;
        }
        self.map.replace(key, self.limits.bind(value)?);
        Ok(())
    }

    pub(crate) fn finish<'b>(self) -> CowVal<'b, 'v> {
        CowVal::owned::<CelMap>(self.map.to_immutable())
    }
}

/// The value `value` holds, if it's an optional, or else `value`.
fn held<'b, 'v>(value: CowVal<'b, 'v>) -> Option<CowVal<'b, 'v>> {
    match unwrap_optional(value) {
        Unwrapped::NotOptional(value) | Unwrapped::Some(value) => Some(value),
        Unwrapped::None => None,
    }
}

/// The list a comprehension builds in place. Each iteration polls once, whatever
/// it adds: see [`Limits::tick`].
pub(crate) struct AccumulatedList<'a, 'v> {
    limits: Limits<'a>,
    list: MutableList<'v>,
}

impl<'v> AccumulatedList<'_, 'v> {
    /// Adds a copy of each of `elements`, a list.
    pub(crate) fn extend(&mut self, elements: CowVal<'_, 'v>) -> Result<(), ExecutionError> {
        for_each_element(elements.as_ref(), |element| {
            self.list.push(self.limits.bind(CowVal::Borrowed(element))?);
            Ok(())
        })
    }

    pub(crate) fn finish(self) -> Box<dyn Val + 'v> {
        Box::new(self.list.to_immutable())
    }
}

/// The map a comprehension builds in place, where no key can be repeated. Each
/// iteration polls once, whatever it adds: see [`Limits::tick`].
pub(crate) struct AccumulatedMap<'a, 'v> {
    limits: Limits<'a>,
    map: MutableMap<'v>,
}

impl<'v> AccumulatedMap<'_, 'v> {
    /// Adds `value` at `key`.
    pub(crate) fn insert(
        &mut self,
        key: CowVal<'_, 'v>,
        value: CowVal<'_, 'v>,
    ) -> Result<(), ExecutionError> {
        let key = key.try_into()?;
        self.map.check_absent(&key)?;
        self.map.replace(key, self.limits.bind(value)?);
        Ok(())
    }

    /// Adds a copy of each entry of `entries`, a map.
    pub(crate) fn extend(&mut self, entries: CowVal<'_, 'v>) -> Result<(), ExecutionError> {
        let limits = self.limits;
        for_each_entry(entries.as_ref(), |key, map| {
            self.insert(CowVal::Borrowed(key), limits.look_up(map, key)?)
        })
    }

    pub(crate) fn finish(self) -> Box<dyn Val + 'v> {
        Box::new(self.map.to_immutable())
    }
}

/// A struct literal being evaluated: see [`Limits::new_struct`].
pub(crate) struct StructBuilder<'a, 'b, 'v> {
    limits: Limits<'a>,
    struct_type: &'b dyn StructType,
    fields: BTreeMap<String, CowVal<'b, 'v>>,
}

impl<'b, 'v> StructBuilder<'_, 'b, 'v> {
    /// Sets the field `name` to `value`, polling ahead of copying it.
    pub(crate) fn field(
        &mut self,
        name: String,
        value: CowVal<'b, 'v>,
    ) -> Result<(), ExecutionError> {
        self.limits.poll_val(&value)?;
        self.fields.insert(name, value);
        Ok(())
    }

    /// The value the struct type makes of the fields.
    pub(crate) fn finish(self) -> Result<CowVal<'b, 'v>, ExecutionError> {
        Ok(CowVal::Owned(self.struct_type.new_value(self.fields)?))
    }
}
