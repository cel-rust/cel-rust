//! What the interpreter does to values that takes time or memory in proportion
//! to their size, as operations of [`Limits`]: the interpreter says what it does,
//! and what bounds the evaluation is seen to here.

use super::{Frame, Limits};
use crate::common::traits::Indexer;
use crate::common::types::list::for_each_element;
use crate::common::types::map::for_each_entry;
use crate::common::types::optional::{unwrap_optional, Unwrapped};
use crate::common::types::{
    CelList, CelMap, CelMapKey, CelOptional, MutableList, MutableMap, Type,
};
use crate::common::value::{BuiltinRef, CowVal, Val};
use crate::footprint;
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
        self.bind(value)
    }

    /// [`own`](Self::own)s `value` for an iteration of a comprehension to bind it
    /// to a variable. The iteration polls once, whatever it binds: see
    /// [`tick`](Self::tick).
    #[inline(always)]
    pub(crate) fn bind<'v>(
        self,
        value: CowVal<'_, 'v>,
    ) -> Result<Box<dyn Val + 'v>, ExecutionError> {
        self.allocate_copy(&value)?;
        Ok(value.into_owned())
    }

    /// Accounts for the copy that owning `value` takes: none if it's owned.
    #[inline(always)]
    fn allocate_copy(self, value: &CowVal<'_, '_>) -> Result<(), ExecutionError> {
        match self.frame {
            Some(frame) if frame.has_allocation_budget() => allocate_if(frame, value, true),
            _ => Ok(()),
        }
    }

    /// Accounts for `result`, which something the interpreter called made, or only
    /// lent: a function, a
    /// [`VariableResolver`](crate::context::VariableResolver), or a container. These
    /// don't account for what they allocate, so that it's only known by now.
    ///
    /// By reference, as is all that's accounted for: every value goes through here,
    /// and moving it takes longer than finding out that there's no budget.
    #[inline(always)]
    pub(crate) fn receive(
        self,
        result: &Result<CowVal<'_, '_>, ExecutionError>,
    ) -> Result<(), ExecutionError> {
        match (self.frame, result) {
            (Some(frame), Ok(value)) if frame.has_allocation_budget() => {
                allocate_if(frame, value, false)
            }
            _ => Ok(()),
        }
    }

    /// Accounts for the copies of values that `error` holds, before going on past
    /// it.
    pub(crate) fn allocate_error(self, error: &ExecutionError) -> Result<(), ExecutionError> {
        self.allocate(|| footprint::of_error(error))
    }

    /// `error`, or `context` in its place if it only says that the operands were of
    /// the wrong types: `context` tells which operator or function they were given
    /// to. The copies of values that `error` holds are accounted for before it goes.
    #[cold]
    pub(crate) fn error_in_context(
        self,
        error: ExecutionError,
        context: impl FnOnce() -> ExecutionError,
    ) -> ExecutionError {
        if !error.is_about_types() {
            return error;
        }
        match self.allocate_error(&error) {
            Ok(()) => context(),
            Err(abort) => abort,
        }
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
        if self.has_allocation_budget() {
            return self.operate_within_budget(name, lhs, rhs, operator);
        }
        match operator(lhs, rhs) {
            Some(result) => Ok(CowVal::Owned(result?.into_owned())),
            None => Err(ExecutionError::unsupported_binary_operator(name, lhs, rhs)),
        }
    }

    /// [`operate`](Self::operate), when there's a budget: out of the way of
    /// evaluations that have none.
    #[inline(never)]
    fn operate_within_budget<'b, 'r, 'v: 'b>(
        self,
        name: &'static str,
        lhs: &'b (dyn Val + 'v),
        rhs: &'b (dyn Val + 'v),
        operator: impl FnOnce(
            &'b (dyn Val + 'v),
            &'b (dyn Val + 'v),
        ) -> Option<Result<CowVal<'b, 'v>, ExecutionError>>,
    ) -> Result<CowVal<'r, 'v>, ExecutionError> {
        let known = match name {
            "add" => footprint::of_sum(lhs, rhs),
            _ => None,
        };
        if let Some(bytes) = known {
            self.allocate(|| bytes)?;
        }
        let result = operator(lhs, rhs)
            .unwrap_or_else(|| Err(ExecutionError::unsupported_binary_operator(name, lhs, rhs)))?;
        if known.is_none() {
            // Whether it's to be copied, or was made.
            self.allocate(|| footprint::of_copy(result.as_ref()))?;
        }
        Ok(CowVal::Owned(result.into_owned()))
    }

    #[inline(always)]
    pub(crate) fn has_allocation_budget(self) -> bool {
        self.frame
            .is_some_and(|frame| frame.has_allocation_budget())
    }

    /// What `container` has at `key`: lent, or made for the occasion.
    #[inline(always)]
    pub(crate) fn look_up<'b, 'v>(
        self,
        container: &'b (dyn Indexer + 'v),
        key: &dyn Val,
    ) -> Result<CowVal<'b, 'v>, ExecutionError> {
        let result = container.get(key);
        self.receive(&result)?;
        result
    }

    /// Indexes `value` with `idx`: a borrowed container hands out a borrow of
    /// the element, an owned one moves the element out. `missing` is given `value`
    /// and returns the error when it cannot be indexed at all.
    ///
    /// A lookup that fails for want of a matching overload (say, a list indexed
    /// with a string) reports `function` applied to the types of `value` and `idx`.
    /// That error is only built when there is one.
    ///
    /// Only the built-in lists and maps are known to be able to give up their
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
                .map_err(|error| self.error_in_context(error, || overload(v.get_type()))),
            CowVal::Owned(b) => {
                let indexer = b.as_indexer().ok_or_else(|| missing(b.as_ref()))?;
                if !matches!(b.as_builtin(), BuiltinRef::List(_) | BuiltinRef::Map(_)) {
                    let element = self
                        .look_up(indexer, idx)
                        .map_err(|error| self.error_in_context(error, || overload(b.get_type())))?;
                    return Ok(CowVal::Owned(self.bind(element)?));
                }
                // `b` is consumed below: keep what an error would need to say about it
                let value_type = b.get_type().to_owned();
                b.into_indexer()
                    .ok_or_else(|| overload(&value_type))?
                    .steal(idx)
                    .map(CowVal::Owned)
                    .map_err(|error| self.error_in_context(error, || overload(&value_type)))
            }
        }
    }

    /// The [`Value`] of `result`, what an expression evaluated to: a copy, even
    /// when it's owned. An error leaves the evaluation here, along with the copies
    /// of values it holds.
    #[inline(always)]
    pub(crate) fn to_value(self, result: Result<CowVal<'_, '_>, ExecutionError>) -> ResolveResult {
        match result {
            Ok(value) => {
                self.allocate(|| footprint::of_conversion(value.as_ref()))?;
                value.as_ref().try_into()
            }
            Err(error) => {
                self.allocate_error(&error)?;
                Err(error)
            }
        }
    }

    /// The list of the [`Value`]s of `values`, polling ahead of each.
    pub(crate) fn to_values<'b, 'v: 'b>(
        self,
        values: impl ExactSizeIterator<Item = Result<CowVal<'b, 'v>, ExecutionError>>,
    ) -> ResolveResult {
        self.allocate(|| footprint::of_list(values.len()))?;
        let mut list = Vec::with_capacity(values.len());
        for value in values {
            if let Ok(value) = &value {
                self.poll_val(value)?;
            }
            list.push(self.to_value(value)?);
        }
        Ok(Value::List(list.into()))
    }

    /// The list literal of `len` elements, to be added one by one.
    #[inline(always)]
    pub(crate) fn list<'v>(self, len: usize) -> Result<ListBuilder<'a, 'v>, ExecutionError> {
        self.allocate(|| footprint::of_list(len))?;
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
        self.allocate(|| footprint::of_map(len))?;
        Ok(MapBuilder {
            limits: self,
            map: MutableMap::with_capacity(len),
            unique_keys,
        })
    }

    /// The list that a comprehension over `range` accumulates.
    pub(crate) fn accumulated_list<'v>(
        self,
        range: &dyn Val,
    ) -> Result<AccumulatedList<'a, 'v>, ExecutionError> {
        let room = size_of_range(range);
        self.allocate(|| footprint::of_list(room))?;
        Ok(AccumulatedList {
            limits: self,
            list: MutableList::with_capacity(room),
            room,
        })
    }

    /// The map that a comprehension over `range` accumulates.
    pub(crate) fn accumulated_map<'v>(
        self,
        range: &dyn Val,
    ) -> Result<AccumulatedMap<'a, 'v>, ExecutionError> {
        let room = size_of_range(range);
        self.allocate(|| footprint::of_map(room))?;
        Ok(AccumulatedMap {
            limits: self,
            map: MutableMap::with_capacity(room),
            room,
        })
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
            accounted: 0,
        }
    }
}

/// Accounts for a copy of `value`, if whether it's borrowed is `borrowed`. Out of
/// the way of evaluations that have no budget.
#[inline(never)]
fn allocate_if(
    frame: &Frame<'_>,
    value: &CowVal<'_, '_>,
    borrowed: bool,
) -> Result<(), ExecutionError> {
    if value.is_borrowed() != borrowed {
        return Ok(());
    }
    frame.allocate(footprint::of_copy(value.as_ref()))
}

/// How many elements a list accumulated over `range` is expected to have.
fn size_of_range(range: &dyn Val) -> usize {
    range
        .as_sizer()
        .map(|s| *s.size().inner() as usize)
        .unwrap_or(0)
}

/// Accounts for a slot of `bytes` in a list or a map that has `room` for so many
/// more of them.
#[inline(always)]
fn take_slot(limits: Limits<'_>, room: &mut usize, bytes: u64) -> Result<(), ExecutionError> {
    match room.checked_sub(1) {
        Some(left) => *room = left,
        None => limits.allocate(|| bytes)?,
    }
    Ok(())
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
        self.limits.allocate_copy(&key)?;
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
    /// How many more elements were accounted for up front.
    room: usize,
}

impl<'v> AccumulatedList<'_, 'v> {
    /// Adds a copy of each of `elements`, a list.
    pub(crate) fn extend(&mut self, elements: CowVal<'_, 'v>) -> Result<(), ExecutionError> {
        for_each_element(elements.as_ref(), |element| {
            take_slot(self.limits, &mut self.room, footprint::LIST_SLOT)?;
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
    /// How many more entries were accounted for up front.
    room: usize,
}

impl<'v> AccumulatedMap<'_, 'v> {
    /// Adds `value` at `key`.
    pub(crate) fn insert(
        &mut self,
        key: CowVal<'_, 'v>,
        value: CowVal<'_, 'v>,
    ) -> Result<(), ExecutionError> {
        take_slot(self.limits, &mut self.room, footprint::MAP_SLOT)?;
        self.limits.allocate_copy(&key)?;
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
    /// What of the struct was accounted for, as its fields were set or before.
    accounted: u64,
}

impl<'b, 'v> StructBuilder<'_, 'b, 'v> {
    /// Sets the field `name` to `value`, polling ahead of copying it.
    pub(crate) fn field(
        &mut self,
        name: &str,
        value: CowVal<'b, 'v>,
    ) -> Result<(), ExecutionError> {
        self.limits.poll_val(&value)?;
        if self.limits.has_allocation_budget() {
            let slot = footprint::of_field(name);
            self.limits.allocate(|| slot)?;
            self.limits.allocate_copy(&value)?;
            self.accounted += slot + footprint::of_copy(value.as_ref());
            // The value set before, if any, won't be part of the struct.
            if let Some(replaced) = self.fields.get(name) {
                self.accounted -= slot + footprint::of_copy(replaced.as_ref());
            }
        }
        self.fields.insert(name.to_owned(), value);
        Ok(())
    }

    /// The value the struct type makes of the fields.
    pub(crate) fn finish(self) -> Result<CowVal<'b, 'v>, ExecutionError> {
        let value = self.struct_type.new_value(self.fields)?;
        // The fields that weren't set may have a default, which only the struct
        // type knows of.
        self.limits
            .allocate(|| footprint::of_copy(value.as_ref()).saturating_sub(self.accounted))?;
        Ok(CowVal::Owned(value))
    }
}

#[cfg(test)]
mod tests {
    use crate::common::traits::{Adder, Indexer, Iterable, Iterator as CelIterator, Negator};
    use crate::common::types::{self, CelString, Type};
    use crate::common::value::{CowVal, StaticVal, Val};
    use crate::footprint;
    use crate::runtime::{Frame, RuntimeOptions};
    use crate::{
        Context, Env, ExecutionError, FunctionContext, Program, ResolveResult, StructDef, Value,
    };
    use std::any::Any;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    const MIB: usize = 1 << 20;

    fn text() -> CelString<'static> {
        CelString::from("a".repeat(MIB))
    }

    /// A map of the application's own, which makes the 1 MiB string it has at each
    /// key when asked for it. Adding to it and negating it make one too.
    #[derive(Debug, Default)]
    struct Lazy {
        keys: Vec<CelString<'static>>,
        lookups: Arc<AtomicU64>,
    }

    impl Lazy {
        fn new(len: usize) -> Self {
            Self {
                keys: (0..len).map(|i| format!("k{i}").into()).collect(),
                lookups: Arc::default(),
            }
        }
    }

    static LAZY_TYPE: Type = types::MAP_TYPE;

    impl Val for Lazy {
        fn get_type(&self) -> &Type {
            &LAZY_TYPE
        }

        fn cel_type() -> &'static Type {
            &LAZY_TYPE
        }

        fn as_adder<'b, 'v>(&'b self) -> Option<&'b (dyn Adder + 'v)>
        where
            Self: 'v,
        {
            Some(self)
        }

        fn as_indexer<'b, 'v>(&'b self) -> Option<&'b (dyn Indexer + 'v)>
        where
            Self: 'v,
        {
            Some(self)
        }

        fn as_iterable<'b, 'v>(&'b self) -> Option<&'b (dyn Iterable + 'v)>
        where
            Self: 'v,
        {
            Some(self)
        }

        fn as_negator<'b, 'v>(&'b self) -> Option<&'b (dyn Negator + 'v)>
        where
            Self: 'v,
        {
            Some(self)
        }

        fn clone_as_boxed<'v>(&self) -> Box<dyn Val + 'v>
        where
            Self: 'v,
        {
            Box::new(Lazy {
                keys: self.keys.clone(),
                lookups: self.lookups.clone(),
            })
        }

        fn as_any(&self) -> Option<&dyn Any> {
            Some(self)
        }
    }

    impl StaticVal for Lazy {}

    impl Adder for Lazy {
        fn add<'b, 'v>(&'b self, _: &(dyn Val + 'v)) -> Result<CowVal<'b, 'v>, ExecutionError>
        where
            Self: 'v,
        {
            Ok(CowVal::owned(text()))
        }
    }

    impl Negator for Lazy {
        fn negate<'v>(&self) -> Result<Box<dyn Val + 'v>, ExecutionError> {
            Ok(Box::new(text()))
        }
    }

    impl Indexer for Lazy {
        fn get<'b, 'v>(&'b self, _: &dyn Val) -> Result<CowVal<'b, 'v>, ExecutionError>
        where
            Self: 'v,
        {
            self.lookups.fetch_add(1, Ordering::Relaxed);
            Ok(CowVal::owned(text()))
        }

        fn steal<'v>(self: Box<Self>, _: &dyn Val) -> Result<Box<dyn Val + 'v>, ExecutionError>
        where
            Self: 'v,
        {
            unreachable!("only built-in containers are stolen from")
        }
    }

    impl Iterable for Lazy {
        fn iter<'b, 'v>(&'b self) -> Box<dyn CelIterator<'b, 'v> + 'b>
        where
            Self: 'v,
        {
            Box::new(Keys(self.keys.iter()))
        }
    }

    struct Keys<'b>(std::slice::Iter<'b, CelString<'static>>);

    impl<'b, 'v> CelIterator<'b, 'v> for Keys<'b> {
        fn next(&mut self) -> Option<&'b (dyn Val + 'v)> {
            self.0.next().map(|key| key as &(dyn Val + 'v))
        }
    }

    /// An `int` as far as CEL is concerned, but one of 64 KiB.
    #[derive(Debug)]
    struct Fat([u8; MIB / 16]);

    static FAT_TYPE: Type = types::INT_TYPE;

    impl Val for Fat {
        fn get_type(&self) -> &Type {
            &FAT_TYPE
        }

        fn cel_type() -> &'static Type {
            &FAT_TYPE
        }

        fn clone_as_boxed<'v>(&self) -> Box<dyn Val + 'v>
        where
            Self: 'v,
        {
            Box::new(Fat(self.0))
        }

        fn as_any(&self) -> Option<&dyn Any> {
            Some(self)
        }
    }

    impl StaticVal for Fat {}

    fn exceeded(limit: usize) -> ResolveResult {
        Err(ExecutionError::AllocationBudgetExceeded {
            limit: limit as u64,
        })
    }

    /// `src`, evaluated within `limit` bytes. `s` is a string of 1 MiB, `lazy` a
    /// [`Lazy`] map of 8 entries, `fat` a [`Fat`] int, and `Defaults` a struct type
    /// whose field `text` defaults to 1 MiB. `ints` is a list of 1000 ints, and
    /// `squares` a map of as many. `big` is a map with a string of 1 MiB at `f`.
    fn run_within(limit: usize, src: &str) -> ResolveResult {
        run_with(limit, src, Lazy::new(8))
    }

    fn run_with(limit: usize, src: &str, lazy: Lazy) -> ResolveResult {
        let mut env = Env::stdlib();
        env.add_library(crate::extensions::TwoVarComprehensions::default())
            .unwrap();
        env.add_extension(crate::extensions::bindings).unwrap();
        env.add_type(
            StructDef::new("Defaults".into())
                .add_field_with_default("text".into(), Box::new(text()))
                .add_field("i".into(), types::INT_TYPE)
                .add_field("other".into(), types::STRING_TYPE),
        )
        .unwrap();
        env.add_type(Type::new_opaque_type("T".repeat(MIB)))
            .unwrap();
        env.set_options(RuntimeOptions::default().with_max_allocated_bytes(limit as u64));
        let env = Arc::new(env);
        let expr = crate::parser::Parser::new()
            .enable_optional_syntax(true)
            .parse(src)
            .ok()
            .filter(|_| src.contains('?'));
        let program = expr.is_none().then(|| env.compile(src).unwrap());
        let mut ctx = Context::with_env(env);
        ctx.add_variable_from_value("s", "a".repeat(MIB));
        #[allow(deprecated)]
        ctx.add_function("fail", |ftx: &FunctionContext| -> ResolveResult {
            Err(ExecutionError::UnsupportedMapIndex(
                ftx.ptx.get_variable("s").unwrap().as_ref().try_into()?,
            ))
        })
        .unwrap();
        ctx.add_variable_from_value("big", HashMap::from([("f", "a".repeat(MIB))]));
        ctx.add_variable_from_value("ints", (0..1000).collect::<Vec<i64>>());
        let squares = (0..1000).map(|i: i64| (i, i * i));
        ctx.add_variable_from_value("squares", squares.collect::<HashMap<_, _>>());
        ctx.add_variable_as_val("lazy", Box::new(lazy));
        ctx.add_variable_as_val("fat", Box::new(Fat([0; MIB / 16])));
        match (expr, program) {
            (Some(expr), _) => ctx.resolve(&expr),
            (None, program) => program.unwrap().execute(&ctx),
        }
    }

    /// Asserts that `src` takes from `mib` MiB to half of one more.
    fn assert_takes(mib: usize, src: &str) {
        let result = run_within(mib * MIB, src);
        assert_eq!(result, exceeded(mib * MIB), "{src} takes less");
        let result = run_within(mib * MIB + MIB / 2, src);
        assert!(result.is_ok(), "{src} takes more: {result:?}");
    }

    #[test]
    fn what_a_container_makes_is_accounted_for() {
        for (src, mib) in [
            ("size(lazy.f) > 0", 1),
            ("size(lazy['f']) > 0", 1),
            ("has(lazy.f)", 1),
            ("size(lazy.f) + size(lazy.f) > 0", 2),
            ("size([lazy, lazy][0].f) > 0", 1),
            ("lazy.?f.hasValue()", 1),
            ("lazy[?'f'].hasValue()", 1),
            ("lazy.all(k, v, size(v) > 0)", 8),
            ("size([1].transformMapEntry(i, v, lazy)) > 0", 8),
        ] {
            assert_takes(mib, src);
        }
    }

    #[test]
    fn a_container_is_gone_over_once() {
        let lazy = Lazy::new(8);
        let lookups = lazy.lookups.clone();
        let src = "size([1].transformMapEntry(i, v, lazy)) > 0";
        assert_eq!(run_with(64 * MIB, src, lazy), Ok(true.into()));
        assert_eq!(lookups.load(Ordering::Relaxed), 8);

        // And no further than the budget allows.
        let lazy = Lazy::new(8);
        let lookups = lazy.lookups.clone();
        assert_eq!(run_with(3 * MIB, src, lazy), exceeded(3 * MIB));
        assert_eq!(lookups.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn what_an_operator_makes_is_accounted_for() {
        assert_takes(1, "size(lazy + 1) > 0");
        assert_takes(1, "size(-lazy) > 0");
        assert_takes(2, "size(s + s) > 0");
    }

    #[test]
    fn what_an_error_holds_is_accounted_for() {
        // Absorbed...
        assert_takes(1, "1 - s == 1 || true");
        assert_takes(2, "1 - s == 1 || 1 - s == 1 || true");
        // Again by each that goes on past it: `exists` holds it back for the next
        // element, if there's one.
        assert_takes(2, "[1].exists(x, 1 - s == 1) || true");
        assert_takes(1, "!{'a': 1}[?s].hasValue()");
        assert_takes(1, &format!("!has({{'a': 1}}.{})", "k".repeat(MIB)));
        // Replaced by one that tells what the operands were given to.
        assert_takes(1, "s < 1 || true");
        assert_takes(1, "{'a': 1}[big] == 1 || true");
        assert_takes(2, "{'a': big}[big] == 1 || true");
        // Made by a function, even if it's one that nothing here makes anymore.
        assert_takes(1, "fail() || true");
        // The names in it count too.
        assert_takes(1, &format!("{} || true", "k".repeat(MIB + 1)));
        // ...or not.
        for src in ["1 - s", "s < 1 || 1 - s == 1", "{'a': 1}[s]"] {
            assert_eq!(run_within(MIB, src), exceeded(MIB), "{src}");
            let result = run_within(4 * MIB, src);
            assert!(result.is_err(), "{src}");
            assert_ne!(result, exceeded(4 * MIB), "{src}");
        }
    }

    #[test]
    fn what_a_struct_defaults_to_is_accounted_for() {
        // Selecting a field of a struct that's done with copies it.
        assert_takes(1, "Defaults{} != Defaults{text: ''} && false || true");
        assert_takes(2, "size(Defaults{}.text) > 0");
        // Copied to set it, and not again.
        assert_takes(1, "Defaults{text: s} != 1");
        assert_takes(2, "Defaults{text: s + s} != 1");
    }

    #[test]
    fn a_field_set_twice_does_not_make_up_for_a_default() {
        assert_takes(1, "Defaults{i: 1} != 1");
        assert_takes(2, "Defaults{other: s, other: ''} != 1");
        assert_takes(3, "Defaults{other: s + s, other: ''} != 1");
    }

    #[test]
    fn what_the_interpreter_comes_to_own_is_accounted_for() {
        for (src, mib) in [
            // Borrowed from a variable, for an optional to hold.
            ("big.?f.hasValue()", 1),
            ("big[?'f'].hasValue()", 1),
            ("size([?big.?f]) == 1", 1),
            // For a comprehension to result in: copied to be bound, and returned.
            ("size(cel.bind(x, s, x)) > 0", 2),
            ("size(cel.bind(x, 1, s)) > 0", 1),
        ] {
            assert_takes(mib, src);
        }
    }

    #[test]
    fn the_name_of_a_type_is_accounted_for() {
        let name = "T".repeat(MIB);
        assert_takes(1, &format!("{name} != 1"));
        assert_takes(2, &name);
        assert_eq!(run_within(1 << 10, "size([int, type(1)])"), Ok(2.into()));
    }

    #[test]
    fn a_large_value_is_accounted_for_whatever_its_kind() {
        let sixteen = vec!["fat"; 16].join(", ");
        assert_takes(1, &format!("size([{sixteen}]) > 0"));
    }

    #[test]
    fn the_room_in_a_list_or_a_map_is_accounted_for() {
        let entries: Vec<_> = (0..1000).map(|i| format!("{i}: 0")).collect();
        let literal = format!("size({{{}}}) == 1000", entries.join(", "));
        for (slot, src) in [
            (footprint::MAP_SLOT, literal.as_str()),
            // As many as there may be, before any is added.
            (footprint::LIST_SLOT, "ints.filter(i, false) == []"),
            (
                footprint::MAP_SLOT,
                "ints.transformMap(i, v, false, 0) == {}",
            ),
            // More than there were thought to be.
            (
                footprint::MAP_SLOT,
                "[1].transformMapEntry(i, v, squares) == squares",
            ),
        ] {
            let slots = 1000 * slot as usize;
            assert_eq!(run_within(slots, src), exceeded(slots), "{src}");
            assert_eq!(run_within(slots + slots / 2, src), Ok(true.into()), "{src}");
        }
    }

    #[test]
    fn a_key_is_accounted_for_in_each_map() {
        assert_takes(1, "size({s: 1}) == 1");
        assert_takes(2, "size([1].transformMapEntry(i, v, {s: 1})) == 1");
    }

    #[test]
    fn the_list_resolve_all_returns_is_accounted_for() {
        let ints = vec![Program::compile("1").unwrap().expression().clone(); 1000];
        let resolve_within = |limit: usize| {
            let mut env = Env::stdlib();
            env.set_options(RuntimeOptions::default().with_max_allocated_bytes(limit as u64));
            Value::resolve_all(&ints, &Context::with_env(Arc::new(env)))
        };
        let size = 1000 * size_of::<Value>();
        assert_eq!(resolve_within(size), exceeded(size));
        assert!(resolve_within(2 * size).is_ok());
    }

    #[test]
    fn threads_that_share_a_frame_never_exceed_the_budget() {
        const LIMIT: u64 = 100_000;
        let options = RuntimeOptions::default().with_max_allocated_bytes(LIMIT);
        for bytes in [1, 7, 999] {
            let frame = Frame::new(&options, None);
            let allocated = AtomicU64::new(0);
            std::thread::scope(|threads| {
                for _ in 0..8 {
                    threads.spawn(|| {
                        while frame.allocate(bytes).is_ok() {
                            allocated.fetch_add(bytes, Ordering::Relaxed);
                        }
                    });
                }
            });
            let allocated = allocated.into_inner();
            assert!(allocated <= LIMIT, "{allocated}");
            assert!(allocated > LIMIT - bytes, "{allocated}");
        }
    }
}
