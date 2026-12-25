//! Sequence collections: list, vec, stack, queue, deque, map, set.
//! All of these are real structures with the documented semantics; a list is
//! an indexed vector, a stack is strict LIFO on a vector, a queue is strict
//! FIFO on a ring-buffer deque.

use std::collections::VecDeque;

use super::{deep_clone, new_ref, values_equal, Value};
use std::sync::Arc;

// ---------------------------------------------------------------- list, vec

#[inline]
pub fn is_non_recursive_scalar(v: &Value) -> bool {
    matches!(
        v,
        Value::Null | Value::Bool(_) | Value::Int(_) | Value::Float(_) | Value::Str(_)
    )
}

#[derive(Debug)]
pub enum VecStorage {
    Empty,
    Int(Vec<i64>),
    Float(Vec<f64>),
    Any(Vec<Value>),
}

#[derive(Debug)]
pub struct VecData {
    storage: VecStorage,
    shape_gen: u64,
    data_gen: u64,
    pub gc_tracked: bool,
}

pub enum VecValueIter<'a> {
    Empty,
    Int(std::slice::Iter<'a, i64>),
    Float(std::slice::Iter<'a, f64>),
    Any(std::slice::Iter<'a, Value>),
}

impl Iterator for VecValueIter<'_> {
    type Item = Value;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            VecValueIter::Empty => None,
            VecValueIter::Int(it) => it.next().copied().map(Value::Int),
            VecValueIter::Float(it) => it.next().copied().map(Value::Float),
            VecValueIter::Any(it) => it.next().cloned(),
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = self.len();
        (len, Some(len))
    }
}

impl ExactSizeIterator for VecValueIter<'_> {
    #[inline]
    fn len(&self) -> usize {
        match self {
            VecValueIter::Empty => 0,
            VecValueIter::Int(it) => it.len(),
            VecValueIter::Float(it) => it.len(),
            VecValueIter::Any(it) => it.len(),
        }
    }
}

impl DoubleEndedIterator for VecValueIter<'_> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        match self {
            VecValueIter::Empty => None,
            VecValueIter::Int(it) => it.next_back().copied().map(Value::Int),
            VecValueIter::Float(it) => it.next_back().copied().map(Value::Float),
            VecValueIter::Any(it) => it.next_back().cloned(),
        }
    }
}

impl Default for VecData {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for VecData {
    fn drop(&mut self) {
        if let VecStorage::Any(ref mut items) = self.storage {
            if items.iter().all(is_non_recursive_scalar) {
                return;
            }
            // F4/A-17: drain nested containers iteratively; the shared helper knows
            // every container type, so mixed chains (list -> stack -> map -> ...)
            // are covered too.
            super::drop_iteratively(std::mem::take(items));
        }
    }
}

impl VecData {
    #[inline]
    pub fn new() -> Self {
        Self {
            storage: VecStorage::Empty,
            shape_gen: 0,
            data_gen: 0,
            gc_tracked: true,
        }
    }

    #[inline]
    pub fn new_untracked() -> Self {
        Self {
            storage: VecStorage::Empty,
            shape_gen: 0,
            data_gen: 0,
            gc_tracked: false,
        }
    }

    #[inline]
    pub fn from_i64(items: Vec<i64>) -> Self {
        Self {
            storage: if items.is_empty() {
                VecStorage::Empty
            } else {
                VecStorage::Int(items)
            },
            shape_gen: 0,
            data_gen: 0,
            gc_tracked: true,
        }
    }

    #[inline]
    pub fn from_i64_untracked(items: Vec<i64>) -> Self {
        Self {
            storage: if items.is_empty() {
                VecStorage::Empty
            } else {
                VecStorage::Int(items)
            },
            shape_gen: 0,
            data_gen: 0,
            gc_tracked: false,
        }
    }

    #[inline]
    pub fn from_f64(items: Vec<f64>) -> Self {
        Self {
            storage: if items.is_empty() {
                VecStorage::Empty
            } else {
                VecStorage::Float(items)
            },
            shape_gen: 0,
            data_gen: 0,
            gc_tracked: true,
        }
    }

    #[inline]
    pub fn from_f64_untracked(items: Vec<f64>) -> Self {
        Self {
            storage: if items.is_empty() {
                VecStorage::Empty
            } else {
                VecStorage::Float(items)
            },
            shape_gen: 0,
            data_gen: 0,
            gc_tracked: false,
        }
    }

    fn classify_storage(items: Vec<Value>) -> VecStorage {
        if items.is_empty() {
            return VecStorage::Empty;
        }
        if items.iter().all(|v| matches!(v, Value::Int(_))) {
            let ints = items
                .into_iter()
                .map(|v| match v {
                    Value::Int(n) => n,
                    _ => unreachable!(),
                })
                .collect();
            return VecStorage::Int(ints);
        }
        if items.iter().all(|v| matches!(v, Value::Float(_))) {
            let floats = items
                .into_iter()
                .map(|v| match v {
                    Value::Float(f) => f,
                    _ => unreachable!(),
                })
                .collect();
            return VecStorage::Float(floats);
        }
        VecStorage::Any(items)
    }

    pub fn from_items(items: Vec<Value>) -> Self {
        Self {
            storage: Self::classify_storage(items),
            shape_gen: 0,
            data_gen: 0,
            gc_tracked: true,
        }
    }

    #[inline]
    pub fn from_items_untracked(items: Vec<Value>) -> Self {
        Self {
            storage: Self::classify_storage(items),
            shape_gen: 0,
            data_gen: 0,
            gc_tracked: false,
        }
    }

    #[inline]
    pub(crate) fn bump_data(&mut self) {
        self.data_gen = self.data_gen.wrapping_add(1);
    }

    #[inline]
    fn bump_shape(&mut self) {
        self.shape_gen = self.shape_gen.wrapping_add(1);
        self.data_gen = self.data_gen.wrapping_add(1);
    }

    #[inline]
    pub fn needs_track_for(&mut self, v: &Value) -> bool {
        if !self.gc_tracked
            && (!is_non_recursive_scalar(v)
                || (self.len() >= 256 && crate::budget::active_mem_cap_mb() > 0))
        {
            self.gc_tracked = true;
            true
        } else {
            false
        }
    }

    /// Approximate backing heap capacity in bytes for `runtime.memory_limit_mb`
    /// accounting (V6).
    #[inline]
    pub fn heap_bytes(&self) -> usize {
        match &self.storage {
            VecStorage::Empty => 0,
            VecStorage::Int(v) => v.capacity().saturating_mul(std::mem::size_of::<i64>()),
            VecStorage::Float(v) => v.capacity().saturating_mul(std::mem::size_of::<f64>()),
            VecStorage::Any(v) => v.capacity().saturating_mul(std::mem::size_of::<Value>()),
        }
    }

    #[inline]
    pub fn storage(&self) -> &VecStorage {
        &self.storage
    }

    #[inline]
    pub fn storage_mut(&mut self) -> &mut VecStorage {
        &mut self.storage
    }

    #[inline]
    pub fn len(&self) -> usize {
        match &self.storage {
            VecStorage::Empty => 0,
            VecStorage::Int(v) => v.len(),
            VecStorage::Float(v) => v.len(),
            VecStorage::Any(v) => v.len(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        match &self.storage {
            VecStorage::Empty => 0,
            VecStorage::Int(v) => v.capacity(),
            VecStorage::Float(v) => v.capacity(),
            VecStorage::Any(v) => v.capacity(),
        }
    }

    #[inline]
    pub fn generation(&self) -> u64 {
        self.data_gen
    }

    #[inline]
    pub fn shape_generation(&self) -> u64 {
        self.shape_gen
    }

    #[inline]
    pub fn get(&self, idx: usize) -> Option<Value> {
        match &self.storage {
            VecStorage::Empty => None,
            VecStorage::Int(v) => v.get(idx).copied().map(Value::Int),
            VecStorage::Float(v) => v.get(idx).copied().map(Value::Float),
            VecStorage::Any(v) => v.get(idx).cloned(),
        }
    }

    #[inline]
    pub fn get_i64(&self, idx: usize) -> Option<i64> {
        match &self.storage {
            VecStorage::Int(v) => v.get(idx).copied(),
            VecStorage::Any(v) => match v.get(idx) {
                Some(&Value::Int(n)) => Some(n),
                _ => None,
            },
            _ => None,
        }
    }

    #[inline]
    pub fn first(&self) -> Option<Value> {
        self.get(0)
    }

    #[inline]
    pub fn last(&self) -> Option<Value> {
        match &self.storage {
            VecStorage::Empty => None,
            VecStorage::Int(v) => v.last().copied().map(Value::Int),
            VecStorage::Float(v) => v.last().copied().map(Value::Float),
            VecStorage::Any(v) => v.last().cloned(),
        }
    }

    #[inline]
    pub fn as_i64_slice(&self) -> Option<&[i64]> {
        match &self.storage {
            VecStorage::Empty => Some(&[]),
            VecStorage::Int(v) => Some(v.as_slice()),
            VecStorage::Float(v) if v.is_empty() => Some(&[]),
            VecStorage::Any(v) if v.is_empty() => Some(&[]),
            _ => None,
        }
    }

    #[inline]
    pub fn as_f64_slice(&self) -> Option<&[f64]> {
        match &self.storage {
            VecStorage::Empty => Some(&[]),
            VecStorage::Float(v) => Some(v.as_slice()),
            VecStorage::Int(v) if v.is_empty() => Some(&[]),
            VecStorage::Any(v) if v.is_empty() => Some(&[]),
            _ => None,
        }
    }

    #[inline]
    pub fn as_any_slice(&self) -> Option<&[Value]> {
        match &self.storage {
            VecStorage::Empty => Some(&[]),
            VecStorage::Any(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    #[inline]
    pub fn has_non_scalar_items(&self) -> bool {
        match &self.storage {
            VecStorage::Any(v) => !v.iter().all(is_non_recursive_scalar),
            _ => false,
        }
    }

    #[inline]
    pub fn iter_values(&self) -> VecValueIter<'_> {
        match &self.storage {
            VecStorage::Empty => VecValueIter::Empty,
            VecStorage::Int(v) => VecValueIter::Int(v.iter()),
            VecStorage::Float(v) => VecValueIter::Float(v.iter()),
            VecStorage::Any(v) => VecValueIter::Any(v.iter()),
        }
    }

    #[inline]
    pub fn clone_items(&self) -> Vec<Value> {
        match &self.storage {
            VecStorage::Empty => Vec::new(),
            VecStorage::Int(v) => v.iter().copied().map(Value::Int).collect(),
            VecStorage::Float(v) => v.iter().copied().map(Value::Float).collect(),
            VecStorage::Any(v) => v.clone(),
        }
    }

    pub fn deep_clone_data(&self) -> Option<Self> {
        match &self.storage {
            VecStorage::Empty => Some(Self::new()),
            VecStorage::Int(v) => Some(Self::from_i64(v.clone())),
            VecStorage::Float(v) => Some(Self::from_f64(v.clone())),
            VecStorage::Any(_) => None,
        }
    }

    fn promote_to_any(&mut self) -> &mut Vec<Value> {
        if !matches!(self.storage, VecStorage::Any(_)) {
            let owned = std::mem::replace(&mut self.storage, VecStorage::Empty);
            let vec = match owned {
                VecStorage::Empty => Vec::new(),
                VecStorage::Int(v) => v.into_iter().map(Value::Int).collect(),
                VecStorage::Float(v) => v.into_iter().map(Value::Float).collect(),
                VecStorage::Any(v) => v,
            };
            self.storage = VecStorage::Any(vec);
            self.bump_shape();
        }
        match &mut self.storage {
            VecStorage::Any(v) => v,
            _ => unreachable!(),
        }
    }

    fn try_promote_to_any(&mut self, extra: usize) -> Result<&mut Vec<Value>, String> {
        if !matches!(self.storage, VecStorage::Any(_)) {
            let len = self.len();
            crate::budget::check_vec_grow::<Value>(0, len.saturating_add(extra))?;
            let mut vec = Vec::new();
            vec.try_reserve_exact(len.saturating_add(extra))
                .map_err(|_| "out of memory: list allocation failed".to_string())?;
            let owned = std::mem::replace(&mut self.storage, VecStorage::Empty);
            match owned {
                VecStorage::Empty => {}
                VecStorage::Int(v) => vec.extend(v.into_iter().map(Value::Int)),
                VecStorage::Float(v) => vec.extend(v.into_iter().map(Value::Float)),
                VecStorage::Any(v) => vec = v,
            }
            self.storage = VecStorage::Any(vec);
            self.bump_shape();
        } else if extra > 0 {
            if let VecStorage::Any(ref mut v) = self.storage {
                if v.capacity().saturating_sub(v.len()) < extra {
                    crate::budget::check_vec_grow::<Value>(v.len(), extra)?;
                    v.try_reserve(extra)
                        .map_err(|_| "out of memory: list allocation failed".to_string())?;
                }
            }
        }
        match &mut self.storage {
            VecStorage::Any(v) => Ok(v),
            _ => unreachable!(),
        }
    }

    #[inline]
    pub fn invalidate(&mut self) {
        self.bump_shape();
    }

    #[inline]
    pub fn push_untracked(&mut self, v: Value) {
        match (&mut self.storage, &v) {
            (VecStorage::Empty, &Value::Int(n)) => self.storage = VecStorage::Int(vec![n]),
            (VecStorage::Empty, &Value::Float(f)) => self.storage = VecStorage::Float(vec![f]),
            (VecStorage::Empty, _) => self.storage = VecStorage::Any(vec![v]),
            (VecStorage::Int(vec), &Value::Int(n)) => vec.push(n),
            (VecStorage::Int(vec), &Value::Float(f)) if vec.is_empty() => {
                self.storage = VecStorage::Float(vec![f]);
            }
            (VecStorage::Int(vec), _) if vec.is_empty() => {
                self.storage = VecStorage::Any(vec![v]);
            }
            (VecStorage::Float(vec), &Value::Float(f)) => vec.push(f),
            (VecStorage::Float(vec), &Value::Int(n)) if vec.is_empty() => {
                self.storage = VecStorage::Int(vec![n]);
            }
            (VecStorage::Float(vec), _) if vec.is_empty() => {
                self.storage = VecStorage::Any(vec![v]);
            }
            (VecStorage::Any(vec), _) => vec.push(v),
            _ => {
                self.promote_to_any().push(v);
            }
        }
    }

    #[inline]
    pub fn push_item(&mut self, v: Value) {
        let self_addr = self as *const _ as usize;
        match (&mut self.storage, &v) {
            (VecStorage::Empty, &Value::Int(n)) => {
                self.storage = VecStorage::Int(vec![n]);
                self.bump_shape();
            }
            (VecStorage::Empty, &Value::Float(f)) => {
                self.storage = VecStorage::Float(vec![f]);
                self.bump_shape();
            }
            (VecStorage::Empty, _) => {
                self.storage = VecStorage::Any(vec![v]);
                self.bump_shape();
            }
            (VecStorage::Int(vec), &Value::Int(n)) => {
                vec.push(n);
                self.bump_shape();
            }
            (VecStorage::Int(vec), &Value::Float(f)) if vec.is_empty() => {
                self.storage = VecStorage::Float(vec![f]);
                self.bump_shape();
            }
            (VecStorage::Int(vec), _) if vec.is_empty() => {
                self.storage = VecStorage::Any(vec![v]);
                self.bump_shape();
            }
            (VecStorage::Float(vec), &Value::Float(f)) => {
                vec.push(f);
                self.bump_shape();
            }
            (VecStorage::Float(vec), &Value::Int(n)) if vec.is_empty() => {
                self.storage = VecStorage::Int(vec![n]);
                self.bump_shape();
            }
            (VecStorage::Float(vec), _) if vec.is_empty() => {
                self.storage = VecStorage::Any(vec![v]);
                self.bump_shape();
            }
            (VecStorage::Any(vec), _) => {
                crate::value::gc::insert_child_barrier(self_addr, &v);
                vec.push(v);
                self.bump_shape();
            }
            _ => {
                crate::value::gc::insert_child_barrier(self_addr, &v);
                self.promote_to_any().push(v);
            }
        }
    }

    #[inline]
    pub fn pop_item(&mut self) -> Option<Value> {
        self.bump_shape();
        match &mut self.storage {
            VecStorage::Empty => None,
            VecStorage::Int(v) => v.pop().map(Value::Int),
            VecStorage::Float(v) => v.pop().map(Value::Float),
            VecStorage::Any(v) => {
                let popped = v.pop();
                if let Some(ref old) = popped {
                    crate::value::gc::drop_child_barrier(old);
                }
                popped
            }
        }
    }

    #[inline]
    pub fn set_item(&mut self, idx: usize, v: Value) {
        let self_addr = self as *const _ as usize;
        match (&mut self.storage, &v) {
            (VecStorage::Int(vec), &Value::Int(n)) => {
                vec[idx] = n;
                self.bump_data();
            }
            (VecStorage::Float(vec), &Value::Float(f)) => {
                vec[idx] = f;
                self.bump_data();
            }
            (VecStorage::Any(vec), _) => {
                crate::value::gc::store_child_barrier(self_addr, &vec[idx], &v);
                vec[idx] = v;
                self.bump_data();
            }
            _ => {
                // Int/Float storage only holds scalars, so the displaced slot
                // needs no SATB record; the promoted slot still gets a card mark.
                crate::value::gc::insert_child_barrier(self_addr, &v);
                self.promote_to_any()[idx] = v;
            }
        }
    }

    #[inline]
    pub fn set_i64_at(&mut self, idx: usize, val: i64) -> bool {
        if idx >= self.len() {
            return false;
        }
        match &mut self.storage {
            VecStorage::Int(vec) => {
                vec[idx] = val;
                self.bump_data();
                true
            }
            VecStorage::Any(vec) => {
                vec[idx] = Value::Int(val);
                self.bump_data();
                true
            }
            VecStorage::Empty | VecStorage::Float(_) => {
                self.promote_to_any()[idx] = Value::Int(val);
                true
            }
        }
    }

    #[inline]
    pub fn set_f64_at(&mut self, idx: usize, val: f64) -> bool {
        if idx >= self.len() {
            return false;
        }
        match &mut self.storage {
            VecStorage::Float(vec) => {
                vec[idx] = val;
                self.bump_data();
                true
            }
            VecStorage::Any(vec) => {
                vec[idx] = Value::Float(val);
                self.bump_data();
                true
            }
            VecStorage::Empty | VecStorage::Int(_) => {
                self.promote_to_any()[idx] = Value::Float(val);
                true
            }
        }
    }

    #[inline]
    pub fn aug_i64_at(
        &mut self,
        idx: usize,
        rhs: i64,
        op: impl FnOnce(i64, i64) -> Option<i64>,
    ) -> bool {
        match &mut self.storage {
            VecStorage::Int(vec) if idx < vec.len() => {
                let Some(next) = op(vec[idx], rhs) else {
                    return false;
                };
                vec[idx] = next;
                self.bump_data();
                true
            }
            VecStorage::Any(vec) if idx < vec.len() => {
                let Value::Int(cur) = vec[idx] else {
                    return false;
                };
                let Some(next) = op(cur, rhs) else {
                    return false;
                };
                vec[idx] = Value::Int(next);
                self.bump_data();
                true
            }
            _ => false,
        }
    }

    #[inline]
    pub fn aug_f64_at(&mut self, idx: usize, rhs: f64, op: impl FnOnce(f64, f64) -> f64) -> bool {
        match &mut self.storage {
            VecStorage::Float(vec) if idx < vec.len() => {
                vec[idx] = op(vec[idx], rhs);
                self.bump_data();
                true
            }
            VecStorage::Any(vec) if idx < vec.len() => {
                let Value::Float(cur) = vec[idx] else {
                    return false;
                };
                vec[idx] = Value::Float(op(cur, rhs));
                self.bump_data();
                true
            }
            _ => false,
        }
    }

    #[inline]
    pub fn insert_item(&mut self, idx: usize, v: Value) {
        let self_addr = self as *const _ as usize;
        crate::value::gc::insert_child_barrier(self_addr, &v);
        match (&mut self.storage, &v) {
            (VecStorage::Empty, &Value::Int(n)) => {
                let mut vec = vec![];
                vec.insert(idx, n);
                self.storage = VecStorage::Int(vec);
                self.bump_shape();
            }
            (VecStorage::Empty, &Value::Float(f)) => {
                let mut vec = vec![];
                vec.insert(idx, f);
                self.storage = VecStorage::Float(vec);
                self.bump_shape();
            }
            (VecStorage::Empty, _) => {
                let mut vec = vec![];
                vec.insert(idx, v);
                self.storage = VecStorage::Any(vec);
                self.bump_shape();
            }
            (VecStorage::Int(vec), &Value::Int(n)) => {
                vec.insert(idx, n);
                self.bump_shape();
            }
            (VecStorage::Float(vec), &Value::Float(f)) => {
                vec.insert(idx, f);
                self.bump_shape();
            }
            (VecStorage::Any(vec), _) => {
                vec.insert(idx, v);
                self.bump_shape();
            }
            _ => {
                self.promote_to_any().insert(idx, v);
            }
        }
    }

    #[inline]
    pub fn remove_item(&mut self, idx: usize) -> Value {
        self.bump_shape();
        match &mut self.storage {
            VecStorage::Empty => panic!("remove_item on empty VecData"),
            VecStorage::Int(v) => Value::Int(v.remove(idx)),
            VecStorage::Float(v) => Value::Float(v.remove(idx)),
            VecStorage::Any(v) => {
                let out = v.remove(idx);
                crate::value::gc::drop_child_barrier(&out);
                out
            }
        }
    }

    #[inline]
    pub fn clear_items(&mut self) {
        self.bump_shape();
        match &mut self.storage {
            VecStorage::Empty => {}
            VecStorage::Int(v) => v.clear(),
            VecStorage::Float(v) => v.clear(),
            VecStorage::Any(v) => {
                for old in v.iter() {
                    crate::value::gc::drop_child_barrier(old);
                }
                v.clear();
            }
        }
    }

    #[inline]
    pub fn extend_items(&mut self, extra: impl IntoIterator<Item = Value>) {
        for v in extra {
            self.push_item(v);
        }
    }

    /// Reserve capacity for `extra` additional elements under configured
    /// memory/allocation caps so container growth cannot abort the host process.
    #[inline]
    pub fn try_reserve_items(&mut self, extra: usize) -> Result<(), String> {
        match &mut self.storage {
            VecStorage::Empty => crate::budget::check_vec_grow::<Value>(0, extra),
            VecStorage::Int(v) => {
                crate::budget::check_vec_grow::<i64>(v.len(), extra)?;
                v.try_reserve(extra)
                    .map_err(|_| "out of memory: list allocation failed".to_string())
            }
            VecStorage::Float(v) => {
                crate::budget::check_vec_grow::<f64>(v.len(), extra)?;
                v.try_reserve(extra)
                    .map_err(|_| "out of memory: list allocation failed".to_string())
            }
            VecStorage::Any(v) => {
                crate::budget::check_vec_grow::<Value>(v.len(), extra)?;
                v.try_reserve(extra)
                    .map_err(|_| "out of memory: list allocation failed".to_string())
            }
        }
    }

    /// Push one item, checking memory/allocation caps whenever the backing
    /// buffer is about to grow.
    #[inline]
    pub fn try_push_item(&mut self, v: Value) -> Result<(), String> {
        let self_addr = self as *const _ as usize;
        match (&mut self.storage, &v) {
            (VecStorage::Empty, &Value::Int(n)) => {
                crate::budget::check_vec_grow::<i64>(0, 1)?;
                let mut vec = Vec::new();
                vec.try_reserve(1)
                    .map_err(|_| "out of memory: list allocation failed".to_string())?;
                vec.push(n);
                self.storage = VecStorage::Int(vec);
                self.bump_shape();
            }
            (VecStorage::Empty, &Value::Float(f)) => {
                crate::budget::check_vec_grow::<f64>(0, 1)?;
                let mut vec = Vec::new();
                vec.try_reserve(1)
                    .map_err(|_| "out of memory: list allocation failed".to_string())?;
                vec.push(f);
                self.storage = VecStorage::Float(vec);
                self.bump_shape();
            }
            (VecStorage::Empty, _) => {
                crate::budget::check_vec_grow::<Value>(0, 1)?;
                let mut vec = Vec::new();
                vec.try_reserve(1)
                    .map_err(|_| "out of memory: list allocation failed".to_string())?;
                crate::value::gc::insert_child_barrier(self_addr, &v);
                vec.push(v);
                self.storage = VecStorage::Any(vec);
                self.bump_shape();
            }
            (VecStorage::Int(vec), &Value::Int(n)) => {
                if vec.len() == vec.capacity() {
                    crate::budget::check_vec_grow::<i64>(vec.len(), 1)?;
                    vec.try_reserve(1)
                        .map_err(|_| "out of memory: list allocation failed".to_string())?;
                }
                vec.push(n);
                self.bump_shape();
            }
            (VecStorage::Float(vec), &Value::Float(f)) => {
                if vec.len() == vec.capacity() {
                    crate::budget::check_vec_grow::<f64>(vec.len(), 1)?;
                    vec.try_reserve(1)
                        .map_err(|_| "out of memory: list allocation failed".to_string())?;
                }
                vec.push(f);
                self.bump_shape();
            }
            (VecStorage::Any(vec), _) => {
                if vec.len() == vec.capacity() {
                    crate::budget::check_vec_grow::<Value>(vec.len(), 1)?;
                    vec.try_reserve(1)
                        .map_err(|_| "out of memory: list allocation failed".to_string())?;
                }
                crate::value::gc::insert_child_barrier(self_addr, &v);
                vec.push(v);
                self.bump_shape();
            }
            (VecStorage::Int(vec), _) if vec.is_empty() => {
                self.storage = VecStorage::Empty;
                return self.try_push_item(v);
            }
            (VecStorage::Float(vec), _) if vec.is_empty() => {
                self.storage = VecStorage::Empty;
                return self.try_push_item(v);
            }
            _ => {
                crate::value::gc::insert_child_barrier(self_addr, &v);
                self.try_promote_to_any(1)?.push(v);
            }
        }
        Ok(())
    }

    #[inline]
    pub fn set_items(&mut self, items: Vec<Value>) {
        self.storage = Self::classify_storage(items);
        self.bump_shape();
    }

    #[inline]
    pub fn take_items(&mut self) -> Vec<Value> {
        self.bump_shape();
        let owned = std::mem::replace(&mut self.storage, VecStorage::Empty);
        match owned {
            VecStorage::Empty => Vec::new(),
            VecStorage::Int(v) => v.into_iter().map(Value::Int).collect(),
            VecStorage::Float(v) => v.into_iter().map(Value::Float).collect(),
            VecStorage::Any(v) => v,
        }
    }

    pub(crate) fn clear_for_pool(&mut self, out: &mut Vec<Value>) -> bool {
        if self.gc_tracked || self.capacity() > 4096 {
            return false;
        }
        match &mut self.storage {
            VecStorage::Empty => {}
            VecStorage::Int(v) => v.clear(),
            VecStorage::Float(v) => v.clear(),
            VecStorage::Any(items) => {
                if items.iter().all(is_non_recursive_scalar) {
                    items.clear();
                } else {
                    for v in items.drain(..) {
                        if !is_non_recursive_scalar(&v) {
                            out.push(v);
                        }
                    }
                }
            }
        }
        self.shape_gen = 0;
        self.data_gen = 0;
        true
    }

    /// Safe slice view over the unboxed `i64` storage (`Empty` yields `&[]`;
    /// homogeneous `Any` of all `Int` compacts in-place to `VecStorage::Int`).
    #[inline]
    pub fn ensure_dense_i64_slice(&mut self) -> Option<&[i64]> {
        match &self.storage {
            VecStorage::Empty => Some(&[]),
            VecStorage::Int(_) => match &self.storage {
                VecStorage::Int(v) => Some(v.as_slice()),
                _ => unreachable!(),
            },
            VecStorage::Float(v) if v.is_empty() => {
                self.storage = VecStorage::Empty;
                self.bump_shape();
                Some(&[])
            }
            VecStorage::Float(_) => None,
            VecStorage::Any(items) => {
                if items.is_empty() {
                    self.storage = VecStorage::Empty;
                    self.bump_shape();
                    return Some(&[]);
                }
                if !items.iter().all(|it| matches!(it, Value::Int(_))) {
                    return None;
                }
                let VecStorage::Any(items) =
                    std::mem::replace(&mut self.storage, VecStorage::Empty)
                else {
                    unreachable!();
                };
                let buf: Vec<i64> = items
                    .into_iter()
                    .map(|it| match it {
                        Value::Int(n) => n,
                        _ => unreachable!(),
                    })
                    .collect();
                self.storage = VecStorage::Int(buf);
                self.bump_shape();
                match &self.storage {
                    VecStorage::Int(v) => Some(v.as_slice()),
                    _ => unreachable!(),
                }
            }
        }
    }

    /// Safe slice view over the unboxed `f64` storage (`Empty` yields `&[]`;
    /// homogeneous `Any` of all `Float` compacts in-place to `VecStorage::Float`).
    #[inline]
    pub fn ensure_dense_f64_slice(&mut self) -> Option<&[f64]> {
        match &self.storage {
            VecStorage::Empty => Some(&[]),
            VecStorage::Float(_) => match &self.storage {
                VecStorage::Float(v) => Some(v.as_slice()),
                _ => unreachable!(),
            },
            VecStorage::Int(v) if v.is_empty() => {
                self.storage = VecStorage::Empty;
                self.bump_shape();
                Some(&[])
            }
            VecStorage::Int(_) => None,
            VecStorage::Any(items) => {
                if items.is_empty() {
                    self.storage = VecStorage::Empty;
                    self.bump_shape();
                    return Some(&[]);
                }
                if !items.iter().all(|it| matches!(it, Value::Float(_))) {
                    return None;
                }
                let VecStorage::Any(items) =
                    std::mem::replace(&mut self.storage, VecStorage::Empty)
                else {
                    unreachable!();
                };
                let buf: Vec<f64> = items
                    .into_iter()
                    .map(|it| match it {
                        Value::Float(f) => f,
                        _ => unreachable!(),
                    })
                    .collect();
                self.storage = VecStorage::Float(buf);
                self.bump_shape();
                match &self.storage {
                    VecStorage::Float(v) => Some(v.as_slice()),
                    _ => unreachable!(),
                }
            }
        }
    }

    /// Ensure an unboxed `i64` backing view exists when every element is `Value::Int`,
    /// returning `(ptr, len, data_gen)`.
    pub fn ensure_dense_i64(&mut self) -> Option<(*const i64, usize, u64)> {
        let (ptr, len) = {
            let s = self.ensure_dense_i64_slice()?;
            (s.as_ptr(), s.len())
        };
        Some((ptr, len, self.data_gen))
    }

    /// Ensure an unboxed `f64` backing view exists when every element is `Value::Float`,
    /// returning `(ptr, len, data_gen)`.
    pub fn ensure_dense_f64(&mut self) -> Option<(*const f64, usize, u64)> {
        let (ptr, len) = {
            let s = self.ensure_dense_f64_slice()?;
            (s.as_ptr(), s.len())
        };
        Some((ptr, len, self.data_gen))
    }

    pub fn method(&mut self, name: &str, args: &[Value]) -> Result<Value, String> {
        match name {
            "len" => {
                want(name, args, 0)?;
                Ok(Value::Int(self.len() as i64))
            }
            "is_empty" => {
                want(name, args, 0)?;
                Ok(Value::Bool(self.is_empty()))
            }
            "clear" => {
                want(name, args, 0)?;
                self.clear_items();
                Ok(Value::Null)
            }
            "capacity" => {
                want(name, args, 0)?;
                Ok(Value::Int(self.capacity() as i64))
            }
            "push" => {
                want(name, args, 1)?;
                self.try_push_item(args[0].clone())?;
                Ok(Value::Null)
            }
            "pop" => {
                want(name, args, 0)?;
                match self.pop_item() {
                    Some(v) => Ok(v),
                    None => Err("pop on an empty list".to_string()),
                }
            }
            "peek" => {
                want(name, args, 0)?;
                match self.last() {
                    Some(v) => Ok(v),
                    None => Err("peek on an empty list".to_string()),
                }
            }
            "get" => {
                want(name, args, 1)?;
                let i = want_index(&args[0], "list.get")?;
                match self.get(i) {
                    Some(v) => Ok(v),
                    None => Err(format!(
                        "index {} out of bounds for length {}",
                        i,
                        self.len()
                    )),
                }
            }
            "set" => {
                want(name, args, 2)?;
                let i = want_index(&args[0], "list.set")?;
                if i < self.len() {
                    self.set_item(i, args[1].clone());
                    Ok(Value::Null)
                } else {
                    Err(format!(
                        "index {} out of bounds for length {}",
                        i,
                        self.len()
                    ))
                }
            }
            "insert" => {
                want(name, args, 2)?;
                let i = want_index(&args[0], "list.insert")?;
                let len = self.len();
                if i > len {
                    return Err(format!(
                        "index {} out of bounds for insert at length {}",
                        i, len
                    ));
                }
                if len == self.capacity() {
                    self.try_reserve_items(1)?;
                }
                self.insert_item(i, args[1].clone());
                Ok(Value::Null)
            }
            "remove_at" => {
                want(name, args, 1)?;
                let i = want_index(&args[0], "list.remove_at")?;
                let len = self.len();
                if i >= len {
                    return Err(format!("index {} out of bounds for length {}", i, len));
                }
                Ok(self.remove_item(i))
            }
            "remove" => {
                want(name, args, 1)?;
                let pos = self.iter_values().position(|v| values_equal(&v, &args[0]));
                match pos {
                    Some(i) => Ok(self.remove_item(i)),
                    None => Err("value not in list".to_string()),
                }
            }
            "index_of" => {
                want(name, args, 1)?;
                let pos = self.iter_values().position(|v| values_equal(&v, &args[0]));
                Ok(Value::Int(pos.map(|p| p as i64).unwrap_or(-1)))
            }
            "contains" => {
                want(name, args, 1)?;
                Ok(Value::Bool(
                    self.iter_values().any(|v| values_equal(&v, &args[0])),
                ))
            }
            "reverse" => {
                want(name, args, 0)?;
                self.bump_shape();
                match &mut self.storage {
                    VecStorage::Empty => {}
                    VecStorage::Int(v) => v.reverse(),
                    VecStorage::Float(v) => v.reverse(),
                    VecStorage::Any(v) => v.reverse(),
                }
                Ok(Value::Null)
            }
            "sort" => {
                want(name, args, 0)?;
                let n = self.len();
                if n >= 128 {
                    let work = n.saturating_mul(n.ilog2().max(1) as usize) / 512;
                    crate::budget::charge_active_budget_work(work.max(1) as i64)?;
                }
                match &mut self.storage {
                    VecStorage::Empty => return Ok(Value::Null),
                    VecStorage::Int(v) => {
                        v.sort_unstable();
                        self.bump_shape();
                        return Ok(Value::Null);
                    }
                    VecStorage::Float(v) => {
                        v.sort_by(|a, b| a.total_cmp(b));
                        self.bump_shape();
                        return Ok(Value::Null);
                    }
                    VecStorage::Any(_) => {}
                }
                let mut vals = self.take_items();
                let all_num = vals
                    .iter()
                    .all(|v| matches!(v, Value::Int(_) | Value::Float(_)));
                let all_str = vals.iter().all(|v| matches!(v, Value::Str(_)));
                if !(all_num || all_str) {
                    self.set_items(vals);
                    return Err(
                        "cannot sort: values are not all numbers or all strings".to_string()
                    );
                }
                vals.sort_by(natural_cmp);
                self.set_items(vals);
                Ok(Value::Null)
            }
            "slice" => {
                if args.is_empty() || args.len() > 2 {
                    return Err(format!(
                        "slice expects 1 or 2 arguments, got {}",
                        args.len()
                    ));
                }
                let len = self.len();
                let a = want_index(&args[0], "list.slice")?;
                let b = if args.len() == 2 {
                    want_index(&args[1], "list.slice")?
                } else {
                    len
                };
                if a > b || b > len {
                    return Err(format!("slice range {}..{} out of bounds", a, b));
                }
                let sliced = match &self.storage {
                    VecStorage::Empty => VecData::new(),
                    VecStorage::Int(v) => VecData::from_i64(v[a..b].to_vec()),
                    VecStorage::Float(v) => VecData::from_f64(v[a..b].to_vec()),
                    VecStorage::Any(v) => {
                        VecData::from_items(v[a..b].iter().map(deep_clone).collect())
                    }
                };
                Ok(Value::List(new_ref(sliced)))
            }
            "__slice" => {
                want(name, args, 2)?;
                let len = self.len();
                let a = resolve_opt_slice_bound(&args[0], len, 0, "slice")?;
                let b = resolve_opt_slice_bound(&args[1], len, len, "slice")?;
                if a >= b {
                    return Ok(Value::List(new_ref(VecData::new())));
                }
                let sliced = match &self.storage {
                    VecStorage::Empty => VecData::new(),
                    VecStorage::Int(v) => VecData::from_i64(v[a..b].to_vec()),
                    VecStorage::Float(v) => VecData::from_f64(v[a..b].to_vec()),
                    VecStorage::Any(v) => {
                        VecData::from_items(v[a..b].iter().map(deep_clone).collect())
                    }
                };
                Ok(Value::List(new_ref(sliced)))
            }
            "join" => {
                want(name, args, 1)?;
                let sep = want_str(&args[0], "list.join")?;
                let len = self.len();
                crate::budget::charge_active_budget_bytes(len.saturating_mul(8))?;
                let items = self.clone_items();
                let joined = join_parts(&items, &sep)?;
                crate::budget::charge_active_budget_bytes(joined.len())?;
                Ok(Value::Str(joined.into()))
            }
            "append" => {
                want(name, args, 1)?;
                let other_len = match &args[0] {
                    Value::List(d) | Value::VecDyn(d) => d.lock().unwrap().len(),
                    other => {
                        return Err(format!(
                            "append expects a list, found {}",
                            super::type_name(other)
                        ))
                    }
                };
                self.try_reserve_items(other_len)?;
                let other = match &args[0] {
                    Value::List(d) | Value::VecDyn(d) => d.lock().unwrap().clone_items(),
                    _ => unreachable!(),
                };
                self.extend_items(other);
                Ok(Value::Null)
            }
            "clone" => {
                want(name, args, 0)?;
                let cloned = match &self.storage {
                    VecStorage::Empty => VecData::new(),
                    VecStorage::Int(v) => VecData::from_i64(v.clone()),
                    VecStorage::Float(v) => VecData::from_f64(v.clone()),
                    VecStorage::Any(v) => VecData::from_items(v.iter().map(deep_clone).collect()),
                };
                Ok(Value::List(new_ref(cloned)))
            }
            "sorted" => {
                want(name, args, 0)?;
                let n = self.len();
                if n >= 128 {
                    let work = n.saturating_mul(n.ilog2().max(1) as usize) / 512;
                    crate::budget::charge_active_budget_work(work.max(1) as i64)?;
                }
                match &self.storage {
                    VecStorage::Empty => return Ok(Value::List(new_ref(VecData::new()))),
                    VecStorage::Int(v) => {
                        let mut out = v.clone();
                        out.sort_unstable();
                        return Ok(Value::List(new_ref(VecData::from_i64(out))));
                    }
                    VecStorage::Float(v) => {
                        let mut out = v.clone();
                        out.sort_by(|a, b| a.total_cmp(b));
                        return Ok(Value::List(new_ref(VecData::from_f64(out))));
                    }
                    VecStorage::Any(_) => {}
                }
                let mut vals = self.clone_items();
                let all_num = vals
                    .iter()
                    .all(|v| matches!(v, Value::Int(_) | Value::Float(_)));
                let all_str = vals.iter().all(|v| matches!(v, Value::Str(_)));
                if !(all_num || all_str) {
                    return Err(
                        "cannot sort: values are not all numbers or all strings".to_string()
                    );
                }
                vals.sort_by(natural_cmp);
                Ok(Value::List(new_ref(VecData::from_items(vals))))
            }
            "reversed" => {
                want(name, args, 0)?;
                let rev = match &self.storage {
                    VecStorage::Empty => VecData::new(),
                    VecStorage::Int(v) => {
                        let mut out = v.clone();
                        out.reverse();
                        VecData::from_i64(out)
                    }
                    VecStorage::Float(v) => {
                        let mut out = v.clone();
                        out.reverse();
                        VecData::from_f64(out)
                    }
                    VecStorage::Any(v) => {
                        let mut out = v.clone();
                        out.reverse();
                        VecData::from_items(out)
                    }
                };
                Ok(Value::List(new_ref(rev)))
            }
            // Phase 5 / LB-34 & LB-47: native Rust numeric reduction kernels on flat lists.
            "sum" => {
                want(name, args, 0)?;
                match &self.storage {
                    VecStorage::Empty => Ok(Value::Int(0)),
                    VecStorage::Float(df) => {
                        if df.is_empty() {
                            return Ok(Value::Int(0));
                        }
                        let mut acc = 0.0f64;
                        for &x in df {
                            acc += x;
                        }
                        if acc == 0.0 {
                            acc = 0.0;
                        }
                        Ok(Value::Float(acc))
                    }
                    VecStorage::Int(di) => {
                        if di.is_empty() {
                            return Ok(Value::Int(0));
                        }
                        let mut isum: i64 = 0;
                        let mut overflowed = false;
                        let mut fsum = 0.0f64;
                        for &x in di {
                            if !overflowed {
                                if let Some(n) = isum.checked_add(x) {
                                    isum = n;
                                } else {
                                    overflowed = true;
                                    fsum = (isum as f64) + (x as f64);
                                }
                            } else {
                                fsum += x as f64;
                            }
                        }
                        Ok(if overflowed {
                            Value::Float(fsum)
                        } else {
                            Value::Int(isum)
                        })
                    }
                    VecStorage::Any(items) => {
                        if items.is_empty() {
                            return Ok(Value::Int(0));
                        }
                        let mut all_int = true;
                        let mut isum: i64 = 0;
                        let mut fsum: f64 = 0.0;
                        for v in items {
                            match v {
                                Value::Int(n) => {
                                    if all_int {
                                        if let Some(next) = isum.checked_add(*n) {
                                            isum = next;
                                        } else {
                                            all_int = false;
                                            fsum = (isum as f64) + (*n as f64);
                                        }
                                    } else {
                                        fsum += *n as f64;
                                    }
                                }
                                Value::Float(f) => {
                                    if all_int {
                                        all_int = false;
                                        fsum = (isum as f64) + *f;
                                    } else {
                                        fsum += *f;
                                    }
                                }
                                other => {
                                    return Err(format!(
                                        "sum expects numeric elements, found {}",
                                        super::type_name(other)
                                    ));
                                }
                            }
                        }
                        if all_int {
                            Ok(Value::Int(isum))
                        } else {
                            if fsum == 0.0 {
                                fsum = 0.0;
                            }
                            Ok(Value::Float(fsum))
                        }
                    }
                }
            }
            "mean" => {
                want(name, args, 0)?;
                let len = self.len();
                if len == 0 {
                    return Err("cannot compute mean of empty list".to_string());
                }
                let sum: f64 = match &self.storage {
                    VecStorage::Empty => unreachable!(),
                    VecStorage::Float(df) => df.iter().copied().sum(),
                    VecStorage::Int(di) => di.iter().map(|&x| x as f64).sum(),
                    VecStorage::Any(items) => {
                        let mut acc = 0.0f64;
                        for v in items {
                            match v {
                                Value::Int(n) => acc += *n as f64,
                                Value::Float(f) => acc += *f,
                                other => {
                                    return Err(format!(
                                        "mean expects numeric elements, found {}",
                                        super::type_name(other)
                                    ));
                                }
                            }
                        }
                        acc
                    }
                };
                let mut out = sum / (len as f64);
                if out == 0.0 {
                    out = 0.0;
                }
                Ok(Value::Float(out))
            }
            "min" => {
                want(name, args, 0)?;
                match &self.storage {
                    VecStorage::Empty => Err("cannot compute min of empty list".to_string()),
                    VecStorage::Float(df) => {
                        if df.is_empty() {
                            return Err("cannot compute min of empty list".to_string());
                        }
                        let mut best = df[0];
                        for &x in &df[1..] {
                            if x.total_cmp(&best) == std::cmp::Ordering::Less {
                                best = x;
                            }
                        }
                        Ok(Value::Float(best))
                    }
                    VecStorage::Int(di) => {
                        if di.is_empty() {
                            return Err("cannot compute min of empty list".to_string());
                        }
                        let mut best = di[0];
                        for &x in &di[1..] {
                            if x < best {
                                best = x;
                            }
                        }
                        Ok(Value::Int(best))
                    }
                    VecStorage::Any(items) => {
                        if items.is_empty() {
                            return Err("cannot compute min of empty list".to_string());
                        }
                        let all_num = items
                            .iter()
                            .all(|v| matches!(v, Value::Int(_) | Value::Float(_)));
                        let all_str = items.iter().all(|v| matches!(v, Value::Str(_)));
                        if !(all_num || all_str) {
                            return Err(
                                "cannot compute min: values are not all numbers or all strings"
                                    .to_string(),
                            );
                        }
                        let mut best = &items[0];
                        for v in &items[1..] {
                            if natural_cmp(v, best) == std::cmp::Ordering::Less {
                                best = v;
                            }
                        }
                        Ok(best.clone())
                    }
                }
            }
            "max" => {
                want(name, args, 0)?;
                match &self.storage {
                    VecStorage::Empty => Err("cannot compute max of empty list".to_string()),
                    VecStorage::Float(df) => {
                        if df.is_empty() {
                            return Err("cannot compute max of empty list".to_string());
                        }
                        let mut best = df[0];
                        for &x in &df[1..] {
                            if x.total_cmp(&best) == std::cmp::Ordering::Greater {
                                best = x;
                            }
                        }
                        Ok(Value::Float(best))
                    }
                    VecStorage::Int(di) => {
                        if di.is_empty() {
                            return Err("cannot compute max of empty list".to_string());
                        }
                        let mut best = di[0];
                        for &x in &di[1..] {
                            if x > best {
                                best = x;
                            }
                        }
                        Ok(Value::Int(best))
                    }
                    VecStorage::Any(items) => {
                        if items.is_empty() {
                            return Err("cannot compute max of empty list".to_string());
                        }
                        let all_num = items
                            .iter()
                            .all(|v| matches!(v, Value::Int(_) | Value::Float(_)));
                        let all_str = items.iter().all(|v| matches!(v, Value::Str(_)));
                        if !(all_num || all_str) {
                            return Err(
                                "cannot compute max: values are not all numbers or all strings"
                                    .to_string(),
                            );
                        }
                        let mut best = &items[0];
                        for v in &items[1..] {
                            if natural_cmp(v, best) == std::cmp::Ordering::Greater {
                                best = v;
                            }
                        }
                        Ok(best.clone())
                    }
                }
            }
            _ => Err(unknown(name, "list")),
        }
    }
}

// ------------------------------------------------- detached list operations

/// Marker returned by a detached mutator when the container changed between the
/// snapshot it resolved against and the commit. The dispatcher retries with a
/// fresh snapshot (bounded); this never reaches user code.
pub const CONFLICT: &str = "spid3r-internal: container changed during commit";

/// Did `cur` keep exactly the elements `snapshot` had, in the same slots?
/// Identity/scalar comparison only — never locks a value, so it is safe to run
/// while holding the container's mutex (see [`crate::value::same_slot`]).
pub fn slots_unchanged(cur: &[Value], snapshot: &[Value]) -> bool {
    cur.len() == snapshot.len()
        && cur
            .iter()
            .zip(snapshot)
            .all(|(a, b)| crate::value::same_slot(a, b))
}

/// Detached list/vec operations (audit A-7): `contains`/`index_of`/`remove`/
/// `slice` compare or deep-clone item values, and an item can be (or reach)
/// the receiver itself — running them under the receiver's Mutex would
/// re-lock it and hang. The dispatcher snapshots `items` with the lock
/// released before calling here; `d` is only re-locked for the tiny
/// structural commit of `remove` (no value traversal under the lock).
pub fn vec_detached(
    d: &crate::value::Ref<VecData>,
    items: &[Value],
    name: &str,
    args: &[Value],
) -> Result<Value, String> {
    match name {
        "contains" => {
            want(name, args, 1)?;
            Ok(Value::Bool(items.iter().any(|v| values_equal(v, &args[0]))))
        }
        "index_of" => {
            want(name, args, 1)?;
            let pos = items.iter().position(|v| values_equal(v, &args[0]));
            Ok(Value::Int(pos.map(|p| p as i64).unwrap_or(-1)))
        }
        "remove" => {
            want(name, args, 1)?;
            let pos = items.iter().position(|v| values_equal(v, &args[0]));
            match pos {
                Some(i) => {
                    let mut g = d.lock().unwrap();
                    // Confirm the slot still holds the element the snapshot
                    // matched (identity/scalar check — no locking), so a
                    // concurrent mutation cannot make us remove a different
                    // element. If it moved, the dispatcher retries.
                    match g.get(i) {
                        Some(ref cur) if crate::value::same_slot(cur, &items[i]) => {
                            Ok(g.remove_item(i))
                        }
                        _ => Err(CONFLICT.to_string()),
                    }
                }
                None => Err("value not in list".to_string()),
            }
        }
        "slice" => {
            if args.is_empty() || args.len() > 2 {
                return Err(format!(
                    "slice expects 1 or 2 arguments, got {}",
                    args.len()
                ));
            }
            let a = want_index(&args[0], "list.slice")?;
            let b = if args.len() == 2 {
                want_index(&args[1], "list.slice")?
            } else {
                items.len()
            };
            if a > b || b > items.len() {
                return Err(format!("slice range {}..{} out of bounds", a, b));
            }
            Ok(Value::List(new_ref(VecData::from_items(
                items[a..b].iter().map(deep_clone).collect(),
            ))))
        }
        "__slice" => {
            want(name, args, 2)?;
            let len = items.len();
            let a = resolve_opt_slice_bound(&args[0], len, 0, "slice")?;
            let b = resolve_opt_slice_bound(&args[1], len, len, "slice")?;
            if a >= b {
                return Ok(Value::List(new_ref(VecData::new())));
            }
            Ok(Value::List(new_ref(VecData::from_items(
                items[a..b].iter().map(deep_clone).collect(),
            ))))
        }
        "join" => {
            want(name, args, 1)?;
            let sep = want_str(&args[0], "list.join")?;
            crate::budget::charge_active_budget_bytes(items.len().saturating_mul(8))?;
            // F-6: auto-stringify via the shared `join_parts` helper. join runs
            // detached from the list's lock because an element may be (or
            // reach) the receiver and `display_value` takes container locks of
            // its own (audit A-7 rationale).
            let joined = join_parts(items, &sep)?;
            crate::budget::charge_active_budget_bytes(joined.len())?;
            Ok(Value::Str(joined.into()))
        }
        "unique" => {
            // LB-36: order-preserving deduplication for homogeneous string/scalar/general lists.
            want(name, args, 0)?;
            let mut out: Vec<Value> = Vec::new();
            let mut seen_keys: super::FxHashSet<super::MapKey> = super::FxHashSet::default();
            let mut seen_other: Vec<Value> = Vec::new();
            for item in items {
                if let Ok(mk) = crate::value::as_map_key(item) {
                    if seen_keys.insert(mk) {
                        out.push(item.clone());
                    }
                } else if !seen_other.iter().any(|v| values_equal(v, item)) {
                    seen_other.push(item.clone());
                    out.push(item.clone());
                }
            }
            Ok(Value::List(new_ref(VecData::from_items(out))))
        }
        "isin" => {
            // LB-36: elementwise membership mask against a list or set.
            want(name, args, 1)?;
            let needle_items: Vec<Value> = match &args[0] {
                Value::List(o) | Value::VecDyn(o) => o.lock().unwrap().clone_items(),
                Value::Set(o) => o.lock().unwrap().items.clone(),
                Value::Tuple(o) => o.lock().unwrap().clone(),
                other => {
                    return Err(format!(
                        "isin expects a list, set, or tuple, found {}",
                        super::type_name(other)
                    ));
                }
            };
            let mut needle_keys: super::FxHashSet<super::MapKey> = super::FxHashSet::default();
            let mut needle_other: Vec<Value> = Vec::new();
            for n in &needle_items {
                if let Ok(mk) = crate::value::as_map_key(n) {
                    needle_keys.insert(mk);
                } else {
                    needle_other.push(n.clone());
                }
            }
            let mask: Vec<Value> = items
                .iter()
                .map(|it| {
                    let hit = match crate::value::as_map_key(it) {
                        Ok(mk) => needle_keys.contains(&mk),
                        Err(_) => needle_other.iter().any(|v| values_equal(v, it)),
                    };
                    Value::Bool(hit)
                })
                .collect();
            Ok(Value::List(new_ref(VecData::from_items(mask))))
        }
        "factorize" => {
            // LB-36: integer-code categorical/label lists into `{ "codes": [...], "uniques": [...] }`.
            want(name, args, 0)?;
            let mut uniques: Vec<Value> = Vec::new();
            let mut key_to_code: super::FxHashMap<super::MapKey, i64> = super::FxHashMap::default();
            let mut codes: Vec<Value> = Vec::with_capacity(items.len());
            for item in items {
                let code = if let Ok(mk) = crate::value::as_map_key(item) {
                    if let Some(&c) = key_to_code.get(&mk) {
                        c
                    } else {
                        let c = uniques.len() as i64;
                        key_to_code.insert(mk, c);
                        uniques.push(item.clone());
                        c
                    }
                } else if let Some(pos) = uniques.iter().position(|u| values_equal(u, item)) {
                    pos as i64
                } else {
                    let c = uniques.len() as i64;
                    uniques.push(item.clone());
                    c
                };
                codes.push(Value::Int(code));
            }
            let entries = vec![
                (
                    super::MapKey::Str("codes".into()),
                    Value::List(new_ref(VecData::from_items(codes))),
                ),
                (
                    super::MapKey::Str("uniques".into()),
                    Value::List(new_ref(VecData::from_items(uniques))),
                ),
            ];
            Ok(Value::Map(new_ref(MapData::from_entries(entries))))
        }
        _ => unreachable!(),
    }
}

/// Extract a numeric `VecData` into a flat `Vec<f64>` (zero-copy clone on
/// `VecStorage::Float`, direct cast on `VecStorage::Int`) for native Rust kernels.
fn vec_to_f64_vec(data: &VecData, op: &str) -> Result<Vec<f64>, String> {
    match &data.storage {
        VecStorage::Empty => Ok(Vec::new()),
        VecStorage::Float(df) => Ok(df.clone()),
        VecStorage::Int(di) => Ok(di.iter().map(|&n| n as f64).collect()),
        VecStorage::Any(items) => {
            let mut out = Vec::with_capacity(items.len());
            for v in items {
                match v {
                    Value::Float(f) => out.push(*f),
                    Value::Int(n) => out.push(*n as f64),
                    other => {
                        return Err(format!(
                            "{op} expects numeric list elements, found {}",
                            super::type_name(other)
                        ));
                    }
                }
            }
            Ok(out)
        }
    }
}

/// Phase 5 / LB-34 & LB-47: native Rust elementwise binary kernels
/// (`vec_add`, `vec_sub`, `vec_mul`, `vec_div`) and `dot` over flat lists
/// (safe against self-aliasing `xs.vec_add(xs)`).
pub fn vec_numeric_binary(
    lhs_ref: &crate::value::Ref<VecData>,
    name: &str,
    args: &[Value],
) -> Result<Value, String> {
    want(name, args, 1)?;
    let lhs_f64: Vec<f64> = {
        let g = lhs_ref.lock().unwrap();
        vec_to_f64_vec(&g, name)?
    };
    let n = lhs_f64.len();
    match &args[0] {
        Value::List(rhs_ref) | Value::VecDyn(rhs_ref) => {
            let rhs_f64: Vec<f64> = if std::sync::Arc::ptr_eq(lhs_ref, rhs_ref) {
                lhs_f64.clone()
            } else {
                let g = rhs_ref.lock().unwrap();
                vec_to_f64_vec(&g, name)?
            };
            if rhs_f64.len() != n {
                return Err(format!(
                    "{name} length mismatch: {} and {}",
                    n,
                    rhs_f64.len()
                ));
            }
            if name == "dot" {
                let mut acc = 0.0f64;
                for i in 0..n {
                    acc += lhs_f64[i] * rhs_f64[i];
                }
                if acc == 0.0 {
                    acc = 0.0;
                }
                return Ok(Value::Float(acc));
            }
            crate::budget::check_vec_grow::<Value>(0, n)?;
            let mut out = Vec::with_capacity(n);
            match name {
                "vec_add" => {
                    for i in 0..n {
                        out.push(Value::Float(lhs_f64[i] + rhs_f64[i]));
                    }
                }
                "vec_sub" => {
                    for i in 0..n {
                        out.push(Value::Float(lhs_f64[i] - rhs_f64[i]));
                    }
                }
                "vec_mul" => {
                    for i in 0..n {
                        out.push(Value::Float(lhs_f64[i] * rhs_f64[i]));
                    }
                }
                "vec_div" => {
                    for i in 0..n {
                        out.push(Value::Float(lhs_f64[i] / rhs_f64[i]));
                    }
                }
                _ => unreachable!("vec_numeric_binary called for '{}'", name),
            }
            Ok(Value::List(new_ref(VecData::from_items_untracked(out))))
        }
        Value::Int(k) if name != "dot" => {
            let s = *k as f64;
            crate::budget::check_vec_grow::<Value>(0, n)?;
            let mut out = Vec::with_capacity(n);
            match name {
                "vec_add" => {
                    for &x in &lhs_f64 {
                        out.push(Value::Float(x + s));
                    }
                }
                "vec_sub" => {
                    for &x in &lhs_f64 {
                        out.push(Value::Float(x - s));
                    }
                }
                "vec_mul" => {
                    for &x in &lhs_f64 {
                        out.push(Value::Float(x * s));
                    }
                }
                "vec_div" => {
                    for &x in &lhs_f64 {
                        out.push(Value::Float(x / s));
                    }
                }
                _ => unreachable!(),
            }
            Ok(Value::List(new_ref(VecData::from_items_untracked(out))))
        }
        Value::Float(s) if name != "dot" => {
            let s = *s;
            crate::budget::check_vec_grow::<Value>(0, n)?;
            let mut out = Vec::with_capacity(n);
            match name {
                "vec_add" => {
                    for &x in &lhs_f64 {
                        out.push(Value::Float(x + s));
                    }
                }
                "vec_sub" => {
                    for &x in &lhs_f64 {
                        out.push(Value::Float(x - s));
                    }
                }
                "vec_mul" => {
                    for &x in &lhs_f64 {
                        out.push(Value::Float(x * s));
                    }
                }
                "vec_div" => {
                    for &x in &lhs_f64 {
                        out.push(Value::Float(x / s));
                    }
                }
                _ => unreachable!(),
            }
            Ok(Value::List(new_ref(VecData::from_items_untracked(out))))
        }
        other => Err(format!(
            "{name} expects a list{}, found {}",
            if name == "dot" { "" } else { " or number" },
            super::type_name(other)
        )),
    }
}

/// F-6: join a list's elements with `sep`. Strings contribute their raw text;
/// every other value contributes its canonical display form (the same text
/// `print`, `string()` and interpolation produce), so `[1, 2].join("-")` is
/// `"1-2"` and `[true, null].join(",")` is `"true,null"`.
fn join_parts(items: &[Value], sep: &str) -> Result<String, String> {
    if items.is_empty() {
        return Ok(String::new());
    }
    let parts: Vec<String> = items
        .iter()
        .map(|v| match v {
            Value::Str(s) => s.to_string(),
            other => crate::value::display_value(other),
        })
        .collect();
    let sep_total = sep
        .len()
        .checked_mul(parts.len().saturating_sub(1))
        .ok_or_else(|| "out of memory: joined string size overflow".to_string())?;
    let mut total = sep_total;
    for p in &parts {
        total = total
            .checked_add(p.len())
            .ok_or_else(|| "out of memory: joined string size overflow".to_string())?;
    }
    crate::budget::check_alloc_fast(total)?;
    let mut out = String::new();
    out.try_reserve_exact(total)
        .map_err(|_| format!("out of memory: cannot allocate string of {} bytes", total))?;
    for (i, p) in parts.iter().enumerate() {
        if i > 0 {
            out.push_str(sep);
        }
        out.push_str(p);
    }
    Ok(out)
}

/// Detached `contains`/`to_list` shared by stack, queue, deque, and ring
/// buffer (audit A-7, same rationale as [`vec_detached`]).
pub fn seq_detached(items: &[Value], name: &str, args: &[Value]) -> Result<Value, String> {
    match name {
        "contains" => {
            want(name, args, 1)?;
            Ok(Value::Bool(items.iter().any(|v| values_equal(v, &args[0]))))
        }
        "to_list" => {
            want(name, args, 0)?;
            Ok(items_to_list_detached(items))
        }
        _ => unreachable!(),
    }
}

/// Deep-clone a value snapshot into a plain list with no container lock held
/// (audit A-7): an item can be (or reach) the source container.
pub fn items_to_list_detached(items: &[Value]) -> Value {
    Value::List(new_ref(VecData::from_items(
        items.iter().map(deep_clone).collect(),
    )))
}

/// Detached set operations (audit A-7, same rationale as [`vec_detached`]).
pub fn set_detached(
    d: &crate::value::Ref<SetData>,
    items: Vec<Value>,
    name: &str,
    args: &[Value],
) -> Result<Value, String> {
    match name {
        "push" | "add" => {
            want(name, args, 1)?;
            if items.iter().any(|x| values_equal(x, &args[0])) {
                return Ok(Value::Null);
            }
            let non_scalar = !is_non_recursive_scalar(&args[0]);
            if non_scalar {
                track_if_untracked(&args[0]);
            }
            let need_track = {
                let mut g = d.lock().unwrap();
                // Verified commit (compare-and-swap): the snapshot said "not
                // present", so re-check that the set still matches the snapshot
                // before inserting — otherwise two tasks adding the same value
                // concurrently could both see "absent" and push duplicates.
                if !slots_unchanged(&g.items, &items) {
                    return Err(CONFLICT.to_string());
                }
                let nt = g.needs_track_for(&args[0]);
                g.push_unchecked(args[0].clone());
                nt
            };
            if need_track {
                crate::value::gc::track(d.clone());
            }
            Ok(Value::Null)
        }
        "remove" => {
            want(name, args, 1)?;
            match items.iter().position(|x| values_equal(x, &args[0])) {
                Some(i) => {
                    let mut g = d.lock().unwrap();
                    // Same-slot re-check as `vec_detached` (no locking): if a
                    // concurrent mutation shifted the slot, retry on a fresh
                    // snapshot instead of removing a different element.
                    match g.items.get(i) {
                        Some(cur) if crate::value::same_slot(cur, &items[i]) => {
                            g.remove_at(i);
                            Ok(Value::Null)
                        }
                        _ => Err(CONFLICT.to_string()),
                    }
                }
                None => Err("value not in set".to_string()),
            }
        }
        "contains" => {
            want(name, args, 1)?;
            Ok(Value::Bool(items.iter().any(|x| values_equal(x, &args[0]))))
        }
        "to_list" => {
            want(name, args, 0)?;
            Ok(items_to_list_detached(&items))
        }
        _ => unreachable!(),
    }
}

// ------------------------------------------------------------------- stack

#[derive(Debug, Default)]
pub struct StackData {
    /// Bottom first, top last.
    pub items: Vec<Value>,
}

impl Drop for StackData {
    fn drop(&mut self) {
        // A-17: a 200k-deep `stack` chain used to abort the process here.
        super::drop_iteratively(std::mem::take(&mut self.items));
    }
}

impl StackData {
    pub fn method(&mut self, name: &str, args: &[Value]) -> Result<Value, String> {
        let self_addr = self as *const _ as usize;
        match name {
            "len" => {
                want(name, args, 0)?;
                Ok(Value::Int(self.items.len() as i64))
            }
            "is_empty" => {
                want(name, args, 0)?;
                Ok(Value::Bool(self.items.is_empty()))
            }
            "clear" => {
                want(name, args, 0)?;
                for old in self.items.iter() {
                    crate::value::gc::drop_child_barrier(old);
                }
                self.items.clear();
                Ok(Value::Null)
            }
            "push" => {
                want(name, args, 1)?;
                if self.items.len() == self.items.capacity() {
                    crate::budget::check_vec_grow::<Value>(self.items.len(), 1)?;
                    self.items
                        .try_reserve(1)
                        .map_err(|_| "out of memory: stack allocation failed".to_string())?;
                }
                crate::value::gc::insert_child_barrier(self_addr, &args[0]);
                self.items.push(args[0].clone());
                Ok(Value::Null)
            }
            "pop" => {
                want(name, args, 0)?;
                match self.items.pop() {
                    Some(v) => {
                        crate::value::gc::drop_child_barrier(&v);
                        Ok(v)
                    }
                    None => Err("pop on an empty stack".to_string()),
                }
            }
            "peek" => {
                want(name, args, 0)?;
                match self.items.last() {
                    Some(v) => Ok(v.clone()),
                    None => Err("peek on an empty stack".to_string()),
                }
            }
            "contains" => {
                want(name, args, 1)?;
                Ok(Value::Bool(
                    self.items.iter().any(|v| values_equal(v, &args[0])),
                ))
            }
            "to_list" => {
                want(name, args, 0)?;
                Ok(Value::List(new_ref(VecData::from_items(
                    self.items.iter().map(deep_clone).collect(),
                ))))
            }
            "clone" => {
                want(name, args, 0)?;
                Ok(Value::Stack(new_ref(StackData {
                    items: self.items.iter().map(deep_clone).collect(),
                })))
            }
            _ => Err(unknown(name, "stack")),
        }
    }
}

// ------------------------------------------------------------- queue, deque

#[derive(Debug, Default)]
pub struct QueueData {
    pub items: VecDeque<Value>,
}

#[derive(Debug, Default)]
pub struct DequeData {
    pub items: VecDeque<Value>,
}

impl Drop for QueueData {
    fn drop(&mut self) {
        // A-17: `VecDeque` has no `take`, so drain into a `Vec` first.
        super::drop_iteratively(self.items.drain(..).collect());
    }
}

impl Drop for DequeData {
    fn drop(&mut self) {
        super::drop_iteratively(self.items.drain(..).collect());
    }
}

impl QueueData {
    pub fn method(&mut self, name: &str, args: &[Value]) -> Result<Value, String> {
        let self_addr = self as *const _ as usize;
        match name {
            "len" => {
                want(name, args, 0)?;
                Ok(Value::Int(self.items.len() as i64))
            }
            "is_empty" => {
                want(name, args, 0)?;
                Ok(Value::Bool(self.items.is_empty()))
            }
            "clear" => {
                want(name, args, 0)?;
                for old in self.items.iter() {
                    crate::value::gc::drop_child_barrier(old);
                }
                self.items.clear();
                Ok(Value::Null)
            }
            "push" => {
                want(name, args, 1)?;
                if self.items.len() == self.items.capacity() {
                    crate::budget::check_vec_grow::<Value>(self.items.len(), 1)?;
                    self.items
                        .try_reserve(1)
                        .map_err(|_| "out of memory: queue allocation failed".to_string())?;
                }
                crate::value::gc::insert_child_barrier(self_addr, &args[0]);
                self.items.push_back(args[0].clone());
                Ok(Value::Null)
            }
            "pop" => {
                want(name, args, 0)?;
                match self.items.pop_front() {
                    Some(v) => {
                        crate::value::gc::drop_child_barrier(&v);
                        Ok(v)
                    }
                    None => Err("pop on an empty queue".to_string()),
                }
            }
            "peek" => {
                want(name, args, 0)?;
                match self.items.front() {
                    Some(v) => Ok(v.clone()),
                    None => Err("peek on an empty queue".to_string()),
                }
            }
            "contains" => {
                want(name, args, 1)?;
                Ok(Value::Bool(
                    self.items.iter().any(|v| values_equal(v, &args[0])),
                ))
            }
            "to_list" => {
                want(name, args, 0)?;
                Ok(Value::List(new_ref(VecData::from_items(
                    self.items.iter().map(deep_clone).collect(),
                ))))
            }
            "clone" => {
                want(name, args, 0)?;
                Ok(Value::Queue(new_ref(QueueData {
                    items: self.items.iter().map(deep_clone).collect(),
                })))
            }
            _ => Err(unknown(name, "queue")),
        }
    }
}

impl DequeData {
    pub fn method(&mut self, name: &str, args: &[Value]) -> Result<Value, String> {
        let self_addr = self as *const _ as usize;
        match name {
            "len" => {
                want(name, args, 0)?;
                Ok(Value::Int(self.items.len() as i64))
            }
            "is_empty" => {
                want(name, args, 0)?;
                Ok(Value::Bool(self.items.is_empty()))
            }
            "clear" => {
                want(name, args, 0)?;
                for old in self.items.iter() {
                    crate::value::gc::drop_child_barrier(old);
                }
                self.items.clear();
                Ok(Value::Null)
            }
            "push_back" | "push" => {
                want(name, args, 1)?;
                if self.items.len() == self.items.capacity() {
                    crate::budget::check_vec_grow::<Value>(self.items.len(), 1)?;
                    self.items
                        .try_reserve(1)
                        .map_err(|_| "out of memory: deque allocation failed".to_string())?;
                }
                crate::value::gc::insert_child_barrier(self_addr, &args[0]);
                self.items.push_back(args[0].clone());
                Ok(Value::Null)
            }
            "push_front" => {
                want(name, args, 1)?;
                if self.items.len() == self.items.capacity() {
                    crate::budget::check_vec_grow::<Value>(self.items.len(), 1)?;
                    self.items
                        .try_reserve(1)
                        .map_err(|_| "out of memory: deque allocation failed".to_string())?;
                }
                crate::value::gc::insert_child_barrier(self_addr, &args[0]);
                self.items.push_front(args[0].clone());
                Ok(Value::Null)
            }
            "pop_back" | "pop" => {
                want(name, args, 0)?;
                match self.items.pop_back() {
                    Some(v) => {
                        crate::value::gc::drop_child_barrier(&v);
                        Ok(v)
                    }
                    None => Err("pop on an empty deque".to_string()),
                }
            }
            "pop_front" => {
                want(name, args, 0)?;
                match self.items.pop_front() {
                    Some(v) => {
                        crate::value::gc::drop_child_barrier(&v);
                        Ok(v)
                    }
                    None => Err("pop_back/front on an empty deque".to_string()),
                }
            }
            "peek_back" | "peek" => {
                want(name, args, 0)?;
                match self.items.back() {
                    Some(v) => Ok(v.clone()),
                    None => Err("peek on an empty deque".to_string()),
                }
            }
            "peek_front" => {
                want(name, args, 0)?;
                match self.items.front() {
                    Some(v) => Ok(v.clone()),
                    None => Err("peek on an empty deque".to_string()),
                }
            }
            "contains" => {
                want(name, args, 1)?;
                Ok(Value::Bool(
                    self.items.iter().any(|v| values_equal(v, &args[0])),
                ))
            }
            "to_list" => {
                want(name, args, 0)?;
                Ok(Value::List(new_ref(VecData::from_items(
                    self.items.iter().map(deep_clone).collect(),
                ))))
            }
            "clone" => {
                want(name, args, 0)?;
                Ok(Value::Deque(new_ref(DequeData {
                    items: self.items.iter().map(deep_clone).collect(),
                })))
            }
            _ => Err(unknown(name, "deque")),
        }
    }
}

// --------------------------------------------------------------------- map

/// Inline tag capacity for small maps (`entries.len() <= SMALL_MAP_MAX`) before
/// lazily allocating the open-addressed `slots` table (Track 3 RT-3).
const SMALL_MAP_MAX: usize = 16;

#[inline]
fn map_tag(hash: u64) -> u8 {
    (hash >> 56) as u8
}

/// Contiguous open-addressed cache of short-key (`<= 15`-byte) integer-valued
/// `MapData` entries matching `ValueV2`'s SSO representation for fast AOT reads.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct DenseSsoI64Slot {
    pub tag: u64,
    pub payload: u64,
    pub val: i64,
}

/// Insertion-ordered map. Keys are null, bool, int, or string; floats are
/// rejected. Missing keys are errors, not silent nulls.
///
/// Storage is an insertion-ordered `Vec` (what `display`, iteration and
/// `keys`/`values`/`items` walk) plus a lightweight index for O(1) `find` and
/// zero-allocation `find_str`:
pub const MAX_SHAPE_TRANSITIONS: usize = 64;
pub const MAX_GLOBAL_SHAPES: usize = 16_384;

/// Cold metadata boxed out of `MapData` so common small runtime maps stay compact (`<= 72` B).
#[derive(Debug, Default)]
pub struct MapColdMeta {
    pub namespace_name: Option<String>,
    pub frozen: Option<Box<super::FxHashSet<super::MapKey>>>,
    pub dense_sso_i64: Option<Vec<DenseSsoI64Slot>>,
}

/// Borrowed view of a map key across both `MapStorage::Shaped` and `MapStorage::General`.
#[derive(Copy, Clone, Debug)]
pub enum MapKeyRef<'a> {
    Null,
    Bool(bool),
    Int(i64),
    Str(&'a super::KeyStr),
}

impl MapKeyRef<'_> {
    #[inline]
    pub fn to_owned_key(&self) -> super::MapKey {
        match *self {
            MapKeyRef::Null => super::MapKey::Null,
            MapKeyRef::Bool(b) => super::MapKey::Bool(b),
            MapKeyRef::Int(i) => super::MapKey::Int(i),
            MapKeyRef::Str(s) => super::MapKey::Str(s.clone()),
        }
    }

    #[inline]
    pub fn to_value(&self) -> Value {
        match *self {
            MapKeyRef::Null => Value::Null,
            MapKeyRef::Bool(b) => Value::Bool(b),
            MapKeyRef::Int(i) => Value::Int(i),
            MapKeyRef::Str(s) => Value::Str(s.as_str().into()),
        }
    }

    #[inline]
    pub fn display(&self) -> String {
        match *self {
            MapKeyRef::Null => "null".to_string(),
            MapKeyRef::Bool(b) => b.to_string(),
            MapKeyRef::Int(i) => i.to_string(),
            MapKeyRef::Str(s) => s.as_str().to_string(),
        }
    }

    #[inline]
    pub fn equals_key(&self, k: &super::MapKey) -> bool {
        match (*self, k) {
            (MapKeyRef::Null, super::MapKey::Null) => true,
            (MapKeyRef::Bool(a), super::MapKey::Bool(b)) => a == *b,
            (MapKeyRef::Int(a), super::MapKey::Int(b)) => a == *b,
            (MapKeyRef::Str(a), super::MapKey::Str(b)) => a.as_bytes() == b.as_bytes(),
            _ => false,
        }
    }

    #[inline]
    pub fn equals_ref(&self, other: &MapKeyRef<'_>) -> bool {
        match (*self, *other) {
            (MapKeyRef::Null, MapKeyRef::Null) => true,
            (MapKeyRef::Bool(a), MapKeyRef::Bool(b)) => a == b,
            (MapKeyRef::Int(a), MapKeyRef::Int(b)) => a == b,
            (MapKeyRef::Str(a), MapKeyRef::Str(b)) => a.as_bytes() == b.as_bytes(),
            _ => false,
        }
    }
}

#[inline]
fn swar_find_str_bytes(
    small_tags: &[u8; SMALL_MAP_MAX],
    n: usize,
    tag: u8,
    mut match_slot: impl FnMut(usize) -> bool,
) -> Option<usize> {
    if n == 0 {
        return None;
    }
    let splat = (tag as u64).wrapping_mul(0x0101_0101_0101_0101);
    let lo = u64::from_le_bytes([
        small_tags[0],
        small_tags[1],
        small_tags[2],
        small_tags[3],
        small_tags[4],
        small_tags[5],
        small_tags[6],
        small_tags[7],
    ]);
    let x = lo ^ splat;
    let mut mask = x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080;
    if n < 8 {
        mask &= (1u64 << (n * 8)) - 1;
    }
    while mask != 0 {
        let i = (mask.trailing_zeros() >> 3) as usize;
        if match_slot(i) {
            return Some(i);
        }
        mask &= mask - 1;
    }
    if n > 8 {
        let hi = u64::from_le_bytes([
            small_tags[8],
            small_tags[9],
            small_tags[10],
            small_tags[11],
            small_tags[12],
            small_tags[13],
            small_tags[14],
            small_tags[15],
        ]);
        let x2 = hi ^ splat;
        let mut mask2 = x2.wrapping_sub(0x0101_0101_0101_0101) & !x2 & 0x8080_8080_8080_8080;
        if n < 16 {
            mask2 &= (1u64 << ((n - 8) * 8)) - 1;
        }
        while mask2 != 0 {
            let i = 8 + ((mask2.trailing_zeros() >> 3) as usize);
            if match_slot(i) {
                return Some(i);
            }
            mask2 &= mask2 - 1;
        }
    }
    None
}

#[inline]
fn swar_find_str_bytes_rev(
    small_tags: &[u8; SMALL_MAP_MAX],
    n: usize,
    tag: u8,
    mut match_slot: impl FnMut(usize) -> bool,
) -> Option<usize> {
    if n == 0 {
        return None;
    }
    let splat = (tag as u64).wrapping_mul(0x0101_0101_0101_0101);
    if n > 8 {
        let hi = u64::from_le_bytes([
            small_tags[8],
            small_tags[9],
            small_tags[10],
            small_tags[11],
            small_tags[12],
            small_tags[13],
            small_tags[14],
            small_tags[15],
        ]);
        let x2 = hi ^ splat;
        let mut mask2 = x2.wrapping_sub(0x0101_0101_0101_0101) & !x2 & 0x8080_8080_8080_8080;
        if n < 16 {
            mask2 &= (1u64 << ((n - 8) * 8)) - 1;
        }
        while mask2 != 0 {
            let b = 7 - ((mask2.leading_zeros() >> 3) as usize);
            if match_slot(8 + b) {
                return Some(8 + b);
            }
            mask2 ^= 1u64 << (b * 8 + 7);
        }
    }
    let lo = u64::from_le_bytes([
        small_tags[0],
        small_tags[1],
        small_tags[2],
        small_tags[3],
        small_tags[4],
        small_tags[5],
        small_tags[6],
        small_tags[7],
    ]);
    let x = lo ^ splat;
    let mut mask = x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080;
    if n < 8 {
        mask &= (1u64 << (n * 8)) - 1;
    }
    while mask != 0 {
        let b = 7 - ((mask.leading_zeros() >> 3) as usize);
        if match_slot(b) {
            return Some(b);
        }
        mask ^= 1u64 << (b * 8 + 7);
    }
    None
}

static NEXT_SHAPE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(2);
static ROOT_MAP_SHAPE: std::sync::OnceLock<Arc<MapShape>> = std::sync::OnceLock::new();

#[inline]
fn alloc_map_shape_id() -> Option<u64> {
    use std::sync::atomic::Ordering;
    let mut cur = NEXT_SHAPE_ID.load(Ordering::Relaxed);
    loop {
        if cur > MAX_GLOBAL_SHAPES as u64 {
            return None;
        }
        match NEXT_SHAPE_ID.compare_exchange_weak(
            cur,
            cur + 1,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(id) => return Some(id),
            Err(actual) => cur = actual,
        }
    }
}

/// Hidden class describing insertion-ordered string keys (`<= SMALL_MAP_MAX`)
/// shared across map instances with identical key sequences.
///
/// Lock ordering: `transitions` is only acquired during structural key transitions
/// while holding the owning `MapData` lock (never inside `transitions` and never on reads).
#[derive(Debug)]
pub struct MapShape {
    pub id: u64,
    pub keys: Box<[super::KeyStr]>,
    pub hashes: Box<[u64]>,
    pub small_tags: [u8; SMALL_MAP_MAX],
    first_transition: std::sync::OnceLock<(super::KeyStr, u64, Arc<MapShape>)>,
    transitions: std::sync::Mutex<Vec<(super::KeyStr, Arc<MapShape>)>>,
}

impl MapShape {
    #[inline]
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Lock-free SWAR lookup for a UTF-8 key using a caller-provided hash.
    #[inline(always)]
    pub fn find_str_bytes_with_hash(&self, s: &[u8], h: u64) -> Option<usize> {
        let n = self.keys.len();
        swar_find_str_bytes(&self.small_tags, n, map_tag(h), |i| {
            self.hashes[i] == h && self.keys[i].eq_bytes(s)
        })
    }

    /// Advance or look up the child shape for appending `key` (whose hash is `hash`).
    pub fn transition(self: &Arc<Self>, key: super::KeyStr, hash: u64) -> Option<Arc<Self>> {
        let cur_len = self.keys.len();
        if cur_len >= SMALL_MAP_MAX {
            return None;
        }
        if let Some((ref fk, fh, ref next)) = self.first_transition.get() {
            if *fh == hash && fk.eq_bytes(key.as_bytes()) {
                return Some(Arc::clone(next));
            }
        }
        let mut trans = self.transitions.lock().unwrap_or_else(|e| e.into_inner());
        for (k, next) in trans.iter() {
            if k.as_bytes() == key.as_bytes() {
                return Some(Arc::clone(next));
            }
        }
        if trans.len() >= MAX_SHAPE_TRANSITIONS {
            return None;
        }
        let id = alloc_map_shape_id()?;
        let mut keys = Vec::with_capacity(cur_len + 1);
        keys.extend(self.keys.iter().cloned());
        keys.push(key.clone());
        let mut hashes = Vec::with_capacity(cur_len + 1);
        hashes.extend_from_slice(&self.hashes);
        hashes.push(hash);
        let mut small_tags = self.small_tags;
        small_tags[cur_len] = map_tag(hash);
        let next = Arc::new(MapShape {
            id,
            keys: keys.into_boxed_slice(),
            hashes: hashes.into_boxed_slice(),
            small_tags,
            first_transition: std::sync::OnceLock::new(),
            transitions: std::sync::Mutex::new(Vec::new()),
        });
        if trans.is_empty() {
            let _ = self
                .first_transition
                .set((key.clone(), hash, Arc::clone(&next)));
        }
        trans.push((key, Arc::clone(&next)));
        Some(next)
    }

    /// Build a shared shape for `keys_hashes` by walking from `root_map_shape()`.
    pub fn from_keys(keys_hashes: &[(super::KeyStr, u64)]) -> Option<Arc<Self>> {
        if keys_hashes.len() > SMALL_MAP_MAX {
            return None;
        }
        let mut cur = root_map_shape();
        for (k, h) in keys_hashes {
            cur = cur.transition(k.clone(), *h)?;
        }
        Some(cur)
    }
}

#[inline]
pub fn root_map_shape() -> Arc<MapShape> {
    ROOT_MAP_SHAPE
        .get_or_init(|| {
            Arc::new(MapShape {
                id: 1,
                keys: Box::default(),
                hashes: Box::default(),
                small_tags: [0; SMALL_MAP_MAX],
                first_transition: std::sync::OnceLock::new(),
                transitions: std::sync::Mutex::new(Vec::new()),
            })
        })
        .clone()
}

/// Fallback representation for maps exceeding `SMALL_MAP_MAX` keys, containing
/// non-string keys, having deletions/duplicates, or hitting shape caps.
#[derive(Debug)]
pub struct GeneralMapStorage {
    pub entries: Vec<(super::MapKey, Value)>,
    small_tags: [u8; SMALL_MAP_MAX],
    small_hashes: [u64; SMALL_MAP_MAX],
    slots: Vec<(u32, u32)>,
}

impl GeneralMapStorage {
    fn from_entries(entries: Vec<(super::MapKey, Value)>) -> Self {
        let mut g = GeneralMapStorage {
            entries,
            small_tags: [0; SMALL_MAP_MAX],
            small_hashes: [0; SMALL_MAP_MAX],
            slots: Vec::new(),
        };
        if g.entries.len() <= SMALL_MAP_MAX {
            for (i, (k, _)) in g.entries.iter().enumerate() {
                let h = super::fx_hash_map_key(k);
                g.small_hashes[i] = h;
                g.small_tags[i] = map_tag(h);
            }
        } else {
            g.rebuild_slots();
        }
        g
    }

    fn from_shape_and_values(shape: &MapShape, values: Vec<Value>) -> Self {
        let mut small_hashes = [0u64; SMALL_MAP_MAX];
        let n = shape.hashes.len().min(SMALL_MAP_MAX);
        small_hashes[..n].copy_from_slice(&shape.hashes[..n]);
        let entries: Vec<(super::MapKey, Value)> = shape
            .keys
            .iter()
            .cloned()
            .map(super::MapKey::Str)
            .zip(values)
            .collect();
        GeneralMapStorage {
            entries,
            small_tags: shape.small_tags,
            small_hashes,
            slots: Vec::new(),
        }
    }

    fn rebuild_slots(&mut self) {
        let cap = (self.entries.len().saturating_mul(2))
            .next_power_of_two()
            .max(32);
        let mut slots = vec![(0u32, 0u32); cap];
        let mask = cap - 1;
        for (i, (k, _)) in self.entries.iter().enumerate() {
            let h = super::fx_hash_map_key(k);
            let h32 = (h >> 32) as u32;
            let mut pos = (h as usize) & mask;
            loop {
                let (sh, idx1) = slots[pos];
                if idx1 == 0 {
                    slots[pos] = (h32, (i + 1) as u32);
                    break;
                }
                if sh == h32 && self.entries[(idx1 - 1) as usize].0 == *k {
                    // Last duplicate wins, matching previous FxHashMap::insert.
                    slots[pos].1 = (i + 1) as u32;
                    break;
                }
                pos = (pos + 1) & mask;
            }
        }
        self.slots = slots;
    }

    fn try_rebuild_slots(&mut self) -> Result<(), String> {
        let cap = (self.entries.len().saturating_mul(2))
            .next_power_of_two()
            .max(32);
        let entry_bytes = self
            .entries
            .len()
            .saturating_mul(std::mem::size_of::<(super::MapKey, Value)>());
        let slot_bytes = cap.saturating_mul(std::mem::size_of::<(u32, u32)>());
        crate::budget::check_alloc_fast(entry_bytes.saturating_add(slot_bytes))?;
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(cap)
            .map_err(|_| "out of memory: map index allocation failed".to_string())?;
        slots.resize(cap, (0u32, 0u32));
        let mask = cap - 1;
        for (i, (k, _)) in self.entries.iter().enumerate() {
            let h = super::fx_hash_map_key(k);
            let h32 = (h >> 32) as u32;
            let mut pos = (h as usize) & mask;
            loop {
                let (sh, idx1) = slots[pos];
                if idx1 == 0 {
                    slots[pos] = (h32, (i + 1) as u32);
                    break;
                }
                if sh == h32 && self.entries[(idx1 - 1) as usize].0 == *k {
                    slots[pos].1 = (i + 1) as u32;
                    break;
                }
                pos = (pos + 1) & mask;
            }
        }
        self.slots = slots;
        Ok(())
    }

    #[inline]
    fn find(&self, k: &super::MapKey) -> Option<usize> {
        let h = super::fx_hash_map_key(k);
        if self.slots.is_empty() {
            let tag = map_tag(h);
            let n = self.entries.len().min(SMALL_MAP_MAX);
            let tags = &self.small_tags[..n];
            for i in (0..n).rev() {
                if tags[i] == tag && self.entries[i].0 == *k {
                    return Some(i);
                }
            }
            return None;
        }
        let h32 = (h >> 32) as u32;
        let mask = self.slots.len() - 1;
        let mut pos = (h as usize) & mask;
        loop {
            let (sh, idx1) = self.slots[pos];
            if idx1 == 0 {
                return None;
            }
            if sh == h32 && self.entries[(idx1 - 1) as usize].0 == *k {
                return Some((idx1 - 1) as usize);
            }
            pos = (pos + 1) & mask;
        }
    }

    #[inline(always)]
    fn get_str_bytes_with_hash(&self, s: &[u8], h: u64) -> Option<&Value> {
        if self.slots.is_empty() {
            let n = self.entries.len().min(SMALL_MAP_MAX);
            let idx = swar_find_str_bytes_rev(&self.small_tags, n, map_tag(h), |i| {
                self.small_hashes[i] == h
                    && matches!(&self.entries[i].0, super::MapKey::Str(k) if k.eq_bytes(s))
            })?;
            return Some(&self.entries[idx].1);
        }
        let h32 = (h >> 32) as u32;
        let mask = self.slots.len() - 1;
        let mut pos = (h as usize) & mask;
        loop {
            let (sh, idx1) = self.slots[pos];
            if idx1 == 0 {
                return None;
            }
            if sh == h32 {
                let idx = idx1.wrapping_sub(1) as usize;
                if let Some((super::MapKey::Str(k), val)) = self.entries.get(idx) {
                    if k.eq_bytes(s) {
                        return Some(val);
                    }
                }
            }
            pos = (pos + 1) & mask;
        }
    }

    #[inline]
    fn find_str_bytes_with_hash(&self, s: &[u8], h: u64) -> Option<usize> {
        if self.slots.is_empty() {
            let tag = map_tag(h);
            let n = self.entries.len().min(SMALL_MAP_MAX);
            let tags = &self.small_tags[..n];
            for i in (0..n).rev() {
                if tags[i] == tag {
                    if let super::MapKey::Str(k) = &self.entries[i].0 {
                        if k.as_bytes() == s {
                            return Some(i);
                        }
                    }
                }
            }
            return None;
        }
        let h32 = (h >> 32) as u32;
        let mask = self.slots.len() - 1;
        let mut pos = (h as usize) & mask;
        loop {
            let (sh, idx1) = self.slots[pos];
            if idx1 == 0 {
                return None;
            }
            if sh == h32 {
                if let super::MapKey::Str(k) = &self.entries[(idx1 - 1) as usize].0 {
                    if k.as_bytes() == s {
                        return Some((idx1 - 1) as usize);
                    }
                }
            }
            pos = (pos + 1) & mask;
        }
    }

    #[inline]
    fn find_int(&self, k: i64) -> Option<usize> {
        let h = super::fxhash::fx_hash_i64(k);
        if self.slots.is_empty() {
            let tag = map_tag(h);
            let n = self.entries.len().min(SMALL_MAP_MAX);
            let tags = &self.small_tags[..n];
            for i in (0..n).rev() {
                if tags[i] == tag {
                    if let super::MapKey::Int(existing) = self.entries[i].0 {
                        if existing == k {
                            return Some(i);
                        }
                    }
                }
            }
            return None;
        }
        let h32 = (h >> 32) as u32;
        let mask = self.slots.len() - 1;
        let mut pos = (h as usize) & mask;
        loop {
            let (sh, idx1) = self.slots[pos];
            if idx1 == 0 {
                return None;
            }
            if sh == h32 {
                if let super::MapKey::Int(existing) = self.entries[(idx1 - 1) as usize].0 {
                    if existing == k {
                        return Some((idx1 - 1) as usize);
                    }
                }
            }
            pos = (pos + 1) & mask;
        }
    }

    #[inline]
    fn try_reserve_entries(&mut self, extra: usize) -> Result<(), String> {
        let new_len = self
            .entries
            .len()
            .checked_add(extra)
            .ok_or_else(|| "out of memory: map size overflow".to_string())?;
        let entry_bytes = new_len
            .checked_mul(std::mem::size_of::<(super::MapKey, Value)>())
            .ok_or_else(|| "out of memory: map allocation overflow".to_string())?;
        let slot_bytes = self
            .slots
            .len()
            .saturating_mul(std::mem::size_of::<(u32, u32)>());
        crate::budget::check_alloc_fast(entry_bytes.saturating_add(slot_bytes))?;
        self.entries
            .try_reserve(extra)
            .map_err(|_| "out of memory: map allocation failed".to_string())
    }

    fn try_set_str_fast(&mut self, s: &str, h: u64, val: Value) -> Result<(), String> {
        let raw = s.as_bytes();
        let self_addr = self as *const _ as usize;
        crate::value::gc::insert_child_barrier(self_addr, &val);
        if self.slots.is_empty() {
            let tag = map_tag(h);
            for i in (0..self.entries.len()).rev() {
                if self.small_tags[i] == tag {
                    if let super::MapKey::Str(existing) = &self.entries[i].0 {
                        if existing.as_bytes() == raw {
                            crate::value::gc::drop_child_barrier(&self.entries[i].1);
                            self.entries[i].1 = val;
                            return Ok(());
                        }
                    }
                }
            }
            if self.entries.len() == self.entries.capacity() {
                self.try_reserve_entries(1)?;
            }
            let idx = self.entries.len();
            let ks = super::intern_key_with_hash(s, h);
            self.entries.push((super::MapKey::Str(ks), val));
            if idx < SMALL_MAP_MAX {
                self.small_tags[idx] = tag;
                self.small_hashes[idx] = h;
            } else if let Err(e) = self.try_rebuild_slots() {
                self.entries.pop();
                return Err(e);
            }
            return Ok(());
        }
        let h32 = (h >> 32) as u32;
        let mask = self.slots.len() - 1;
        let mut pos = (h as usize) & mask;
        loop {
            let (sh, idx1) = self.slots[pos];
            if idx1 == 0 {
                if self.entries.len() == self.entries.capacity() {
                    self.try_reserve_entries(1)?;
                }
                let idx = self.entries.len();
                let ks = super::intern_key_with_hash(s, h);
                self.entries.push((super::MapKey::Str(ks), val));
                if self.entries.len() * 10 >= self.slots.len() * 7 {
                    if let Err(e) = self.try_rebuild_slots() {
                        self.entries.pop();
                        return Err(e);
                    }
                } else {
                    self.slots[pos] = (h32, (idx + 1) as u32);
                }
                return Ok(());
            }
            if sh == h32 {
                if let super::MapKey::Str(existing) = &self.entries[(idx1 - 1) as usize].0 {
                    if existing.as_bytes() == raw {
                        crate::value::gc::drop_child_barrier(&self.entries[(idx1 - 1) as usize].1);
                        self.entries[(idx1 - 1) as usize].1 = val;
                        return Ok(());
                    }
                }
            }
            pos = (pos + 1) & mask;
        }
    }

    fn try_set_key(&mut self, k: super::MapKey, val: Value) -> Result<(), String> {
        let h = super::fx_hash_map_key(&k);
        let k = match k {
            super::MapKey::Str(super::KeyStr::Thin(ref t)) if t.len() <= 64 => {
                super::MapKey::Str(super::intern_key_from_thin(t, h))
            }
            other => other,
        };
        let self_addr = self as *const _ as usize;
        crate::value::gc::insert_child_barrier(self_addr, &val);
        if self.slots.is_empty() {
            let tag = map_tag(h);
            for i in (0..self.entries.len()).rev() {
                if self.small_tags[i] == tag && self.small_hashes[i] == h && self.entries[i].0 == k
                {
                    crate::value::gc::drop_child_barrier(&self.entries[i].1);
                    self.entries[i].1 = val;
                    return Ok(());
                }
            }
            if self.entries.len() == self.entries.capacity() {
                self.try_reserve_entries(1)?;
            }
            let idx = self.entries.len();
            self.entries.push((k, val));
            if idx < SMALL_MAP_MAX {
                self.small_tags[idx] = tag;
                self.small_hashes[idx] = h;
            } else if let Err(e) = self.try_rebuild_slots() {
                self.entries.pop();
                return Err(e);
            }
            return Ok(());
        }
        let h32 = (h >> 32) as u32;
        let mask = self.slots.len() - 1;
        let mut pos = (h as usize) & mask;
        loop {
            let (sh, idx1) = self.slots[pos];
            if idx1 == 0 {
                if self.entries.len() == self.entries.capacity() {
                    self.try_reserve_entries(1)?;
                }
                let idx = self.entries.len();
                self.entries.push((k, val));
                if self.entries.len() * 10 >= self.slots.len() * 7 {
                    if let Err(e) = self.try_rebuild_slots() {
                        self.entries.pop();
                        return Err(e);
                    }
                } else {
                    self.slots[pos] = (h32, (idx + 1) as u32);
                }
                return Ok(());
            }
            if sh == h32 && self.entries[(idx1 - 1) as usize].0 == k {
                crate::value::gc::drop_child_barrier(&self.entries[(idx1 - 1) as usize].1);
                self.entries[(idx1 - 1) as usize].1 = val;
                return Ok(());
            }
            pos = (pos + 1) & mask;
        }
    }

    fn set_key(&mut self, k: super::MapKey, val: Value) {
        let h = super::fx_hash_map_key(&k);
        let k = match k {
            super::MapKey::Str(super::KeyStr::Thin(ref t)) if t.len() <= 64 => {
                super::MapKey::Str(super::intern_key_from_thin(t, h))
            }
            other => other,
        };
        let self_addr = self as *const _ as usize;
        crate::value::gc::insert_child_barrier(self_addr, &val);
        if self.slots.is_empty() {
            let tag = map_tag(h);
            for i in (0..self.entries.len()).rev() {
                if self.small_tags[i] == tag && self.small_hashes[i] == h && self.entries[i].0 == k
                {
                    crate::value::gc::drop_child_barrier(&self.entries[i].1);
                    self.entries[i].1 = val;
                    return;
                }
            }
            let idx = self.entries.len();
            self.entries.push((k, val));
            if idx < SMALL_MAP_MAX {
                self.small_tags[idx] = tag;
                self.small_hashes[idx] = h;
            } else {
                self.rebuild_slots();
            }
            return;
        }
        let h32 = (h >> 32) as u32;
        let mask = self.slots.len() - 1;
        let mut pos = (h as usize) & mask;
        loop {
            let (sh, idx1) = self.slots[pos];
            if idx1 == 0 {
                let idx = self.entries.len();
                self.entries.push((k, val));
                if self.entries.len() * 10 >= self.slots.len() * 7 {
                    self.rebuild_slots();
                } else {
                    self.slots[pos] = (h32, (idx + 1) as u32);
                }
                return;
            }
            if sh == h32 && self.entries[(idx1 - 1) as usize].0 == k {
                crate::value::gc::drop_child_barrier(&self.entries[(idx1 - 1) as usize].1);
                self.entries[(idx1 - 1) as usize].1 = val;
                return;
            }
            pos = (pos + 1) & mask;
        }
    }

    fn remove_at(&mut self, i: usize) -> Value {
        let v = self.entries.remove(i).1;
        crate::value::gc::drop_child_barrier(&v);
        if self.slots.is_empty() {
            for j in i..self.entries.len() {
                self.small_tags[j] = self.small_tags[j + 1];
                self.small_hashes[j] = self.small_hashes[j + 1];
            }
        } else if self.entries.len() <= SMALL_MAP_MAX {
            self.slots.clear();
            for (j, (ek, _)) in self.entries.iter().enumerate() {
                let h = super::fx_hash_map_key(ek);
                self.small_hashes[j] = h;
                self.small_tags[j] = map_tag(h);
            }
        } else {
            self.rebuild_slots();
        }
        v
    }
}

#[derive(Debug)]
pub enum MapStorage {
    Shaped {
        shape: Arc<MapShape>,
        values: Vec<Value>,
    },
    General(Box<GeneralMapStorage>),
}

pub enum MapEntriesIter<'a> {
    Shaped {
        keys: &'a [super::KeyStr],
        values: &'a [Value],
        pos: usize,
    },
    General {
        entries: &'a [(super::MapKey, Value)],
        pos: usize,
    },
}

impl<'a> Iterator for MapEntriesIter<'a> {
    type Item = (MapKeyRef<'a>, &'a Value);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            MapEntriesIter::Shaped { keys, values, pos } => {
                if *pos < keys.len() && *pos < values.len() {
                    let i = *pos;
                    *pos = i + 1;
                    Some((MapKeyRef::Str(&keys[i]), &values[i]))
                } else {
                    None
                }
            }
            MapEntriesIter::General { entries, pos } => {
                if *pos < entries.len() {
                    let i = *pos;
                    *pos = i + 1;
                    let (ref k, ref v) = entries[i];
                    let kr = match k {
                        super::MapKey::Null => MapKeyRef::Null,
                        super::MapKey::Bool(b) => MapKeyRef::Bool(*b),
                        super::MapKey::Int(n) => MapKeyRef::Int(*n),
                        super::MapKey::Str(s) => MapKeyRef::Str(s),
                    };
                    Some((kr, v))
                } else {
                    None
                }
            }
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = match self {
            MapEntriesIter::Shaped { keys, values, pos } => {
                keys.len().min(values.len()).saturating_sub(*pos)
            }
            MapEntriesIter::General { entries, pos } => entries.len().saturating_sub(*pos),
        };
        (rem, Some(rem))
    }
}

pub enum MapValuesIter<'a> {
    Shaped(std::slice::Iter<'a, Value>),
    General(std::slice::Iter<'a, (super::MapKey, Value)>),
}

impl<'a> Iterator for MapValuesIter<'a> {
    type Item = &'a Value;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            MapValuesIter::Shaped(it) => it.next(),
            MapValuesIter::General(it) => it.next().map(|(_, v)| v),
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            MapValuesIter::Shaped(it) => it.size_hint(),
            MapValuesIter::General(it) => it.size_hint(),
        }
    }
}

/// Ordered key-value map (`MapStorage::Shaped` with shared hidden class `MapShape`
/// for `<= 16` unique string keys; `MapStorage::General` fallback otherwise).
/// Cold metadata (`namespace_name`, `frozen`, `dense_sso_i64`) is boxed into `cold`.
#[derive(Debug)]
pub struct MapData {
    storage: MapStorage,
    /// Cold metadata boxed out of the common hot-path map layout.
    pub cold: Option<Box<MapColdMeta>>,
    /// Monotonic mutation counter (Phase 5). Bumped by every value or
    /// structural mutation so unshaped inline caches can detect invalidation.
    pub generation: u64,
    /// True when this map is a **module namespace** — the value bound to an
    /// import alias (`import "m" as mu`).
    pub namespace: bool,
    /// True when this map is a sealed enum variant constructed by a lowered
    /// `enum` constructor (`S1`).
    pub enum_variant: bool,
    pub gc_tracked: bool,
}

const _: () = assert!(std::mem::size_of::<MapData>() <= 72);

impl Default for MapData {
    fn default() -> Self {
        Self::from_entries(Vec::new())
    }
}

impl Drop for MapData {
    fn drop(&mut self) {
        if let Some(ref mut cold) = self.cold {
            cold.dense_sso_i64 = None;
        }
        match &mut self.storage {
            MapStorage::Shaped { values, .. } => {
                if values.iter().all(is_non_recursive_scalar) {
                    return;
                }
                let drained = std::mem::take(values);
                super::drop_iteratively(drained);
            }
            MapStorage::General(g) => {
                if g.entries.iter().all(|(_, v)| is_non_recursive_scalar(v)) {
                    return;
                }
                // F4/A-17: iterative teardown through the shared helper. Only values are
                // walked; keys (`MapKey`) are hashable scalars and drop inline.
                let entries = std::mem::take(&mut g.entries);
                super::drop_iteratively(entries.into_iter().map(|(_, v)| v).collect());
            }
        }
    }
}

#[inline]
fn try_reserve_values(values: &mut Vec<Value>, extra: usize) -> Result<(), String> {
    if values.capacity().saturating_sub(values.len()) < extra {
        let new_len = values
            .len()
            .checked_add(extra)
            .ok_or_else(|| "out of memory: map size overflow".to_string())?;
        let val_bytes = new_len
            .checked_mul(std::mem::size_of::<Value>())
            .ok_or_else(|| "out of memory: map allocation overflow".to_string())?;
        crate::budget::check_alloc_fast(val_bytes)?;
        values
            .try_reserve(extra)
            .map_err(|_| "out of memory: map allocation failed".to_string())?;
    }
    Ok(())
}

impl MapData {
    fn build_storage(entries: Vec<(super::MapKey, Value)>) -> MapStorage {
        if entries.is_empty() {
            return MapStorage::Shaped {
                shape: root_map_shape(),
                values: Vec::with_capacity(entries.capacity().min(SMALL_MAP_MAX)),
            };
        }
        if entries.len() <= SMALL_MAP_MAX {
            let mut hashes = [0u64; SMALL_MAP_MAX];
            let mut all_unique_str = true;
            'check: for (i, (k, _)) in entries.iter().enumerate() {
                let super::MapKey::Str(ref ks) = k else {
                    all_unique_str = false;
                    break;
                };
                let h = super::fxhash::fx_hash_bytes(ks.as_bytes());
                for (j, prev_h) in hashes.iter().enumerate().take(i) {
                    if *prev_h == h {
                        if let super::MapKey::Str(ref pk) = entries[j].0 {
                            if pk.as_bytes() == ks.as_bytes() {
                                all_unique_str = false;
                                break 'check;
                            }
                        }
                    }
                }
                hashes[i] = h;
            }
            if all_unique_str {
                let mut cur = root_map_shape();
                let mut ok = true;
                for (i, (k, _)) in entries.iter().enumerate() {
                    let super::MapKey::Str(ref ks) = k else {
                        ok = false;
                        break;
                    };
                    let key = match ks {
                        super::KeyStr::Thin(ref t) if t.len() <= 64 => {
                            super::intern_key_from_thin(t, hashes[i])
                        }
                        other => other.clone(),
                    };
                    let Some(next) = cur.transition(key, hashes[i]) else {
                        ok = false;
                        break;
                    };
                    cur = next;
                }
                if ok {
                    let values: Vec<Value> = entries.into_iter().map(|(_, v)| v).collect();
                    return MapStorage::Shaped { shape: cur, values };
                }
            }
        }
        MapStorage::General(Box::new(GeneralMapStorage::from_entries(entries)))
    }

    /// Build a map from entries (last duplicate wins for lookup, preserving raw length
    /// on duplicate keys). The only sanctioned way to construct `MapData`.
    pub fn from_entries(entries: Vec<(super::MapKey, Value)>) -> MapData {
        MapData {
            storage: Self::build_storage(entries),
            cold: None,
            generation: 0,
            namespace: false,
            enum_variant: false,
            gc_tracked: true,
        }
    }

    /// Build a map outside the cycle-GC registry (`gc_tracked: false`) when the
    /// constructor knows its entries contain no cycles (e.g. `json_parse`).
    #[inline]
    pub fn from_entries_untracked(
        entries: Vec<(super::MapKey, Value)>,
        small_tags: [u8; SMALL_MAP_MAX],
    ) -> MapData {
        if entries.is_empty() {
            return MapData {
                storage: MapStorage::Shaped {
                    shape: root_map_shape(),
                    values: Vec::with_capacity(entries.capacity().min(SMALL_MAP_MAX)),
                },
                cold: None,
                generation: 0,
                namespace: false,
                enum_variant: false,
                gc_tracked: false,
            };
        }
        let _ = small_tags;
        MapData {
            storage: Self::build_storage(entries),
            cold: None,
            generation: 0,
            namespace: false,
            enum_variant: false,
            gc_tracked: false,
        }
    }

    /// Build a small map (`entries.len() <= SMALL_MAP_MAX`).
    #[inline]
    pub fn from_entries_with_tags(
        entries: Vec<(super::MapKey, Value)>,
        small_tags: [u8; SMALL_MAP_MAX],
    ) -> MapData {
        debug_assert!(entries.len() <= SMALL_MAP_MAX);
        let _ = small_tags;
        Self::from_entries(entries)
    }

    #[inline]
    pub fn len(&self) -> usize {
        match &self.storage {
            MapStorage::Shaped { values, .. } => values.len(),
            MapStorage::General(g) => g.entries.len(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn shape_id(&self) -> u64 {
        match &self.storage {
            MapStorage::Shaped { shape, .. } => shape.id,
            MapStorage::General(_) => 0,
        }
    }

    #[inline]
    pub fn is_shaped(&self) -> bool {
        matches!(self.storage, MapStorage::Shaped { .. })
    }

    #[inline]
    pub fn has_hash_slots(&self) -> bool {
        match &self.storage {
            MapStorage::Shaped { .. } => false,
            MapStorage::General(g) => !g.slots.is_empty(),
        }
    }

    #[inline]
    pub fn storage(&self) -> &MapStorage {
        &self.storage
    }

    #[inline]
    pub fn namespace_name(&self) -> Option<&str> {
        self.cold
            .as_deref()
            .and_then(|c| c.namespace_name.as_deref())
    }

    #[inline]
    pub fn cloned_frozen(&self) -> super::FxHashSet<super::MapKey> {
        self.cold
            .as_deref()
            .and_then(|c| c.frozen.as_deref())
            .cloned()
            .unwrap_or_default()
    }

    #[inline]
    pub fn has_frozen(&self) -> bool {
        self.cold.as_deref().is_some_and(|c| c.frozen.is_some())
    }

    #[inline]
    pub fn get_value_at(&self, i: usize) -> Option<&Value> {
        match &self.storage {
            MapStorage::Shaped { values, .. } => values.get(i),
            MapStorage::General(g) => g.entries.get(i).map(|(_, v)| v),
        }
    }

    #[inline]
    pub fn get_value_at_mut(&mut self, i: usize) -> Option<&mut Value> {
        match &mut self.storage {
            MapStorage::Shaped { values, .. } => values.get_mut(i),
            MapStorage::General(g) => g.entries.get_mut(i).map(|(_, v)| v),
        }
    }

    #[inline]
    pub fn key_eq_at(&self, i: usize, k: &super::MapKey) -> bool {
        match &self.storage {
            MapStorage::Shaped { shape, .. } => match (shape.keys.get(i), k) {
                (Some(sk), super::MapKey::Str(target)) => sk.as_bytes() == target.as_bytes(),
                _ => false,
            },
            MapStorage::General(g) => g.entries.get(i).is_some_and(|(ek, _)| ek == k),
        }
    }

    #[inline]
    pub fn key_str_eq_at(&self, i: usize, s: &str) -> bool {
        match &self.storage {
            MapStorage::Shaped { shape, .. } => shape
                .keys
                .get(i)
                .is_some_and(|sk| sk.as_bytes() == s.as_bytes()),
            MapStorage::General(g) => g.entries.get(i).is_some_and(
                |(ek, _)| matches!(ek, super::MapKey::Str(ks) if ks.as_bytes() == s.as_bytes()),
            ),
        }
    }

    #[inline]
    pub fn iter_entries(&self) -> MapEntriesIter<'_> {
        match &self.storage {
            MapStorage::Shaped { shape, values } => MapEntriesIter::Shaped {
                keys: &shape.keys,
                values,
                pos: 0,
            },
            MapStorage::General(g) => MapEntriesIter::General {
                entries: &g.entries,
                pos: 0,
            },
        }
    }

    #[inline]
    pub fn iter_values(&self) -> MapValuesIter<'_> {
        match &self.storage {
            MapStorage::Shaped { values, .. } => MapValuesIter::Shaped(values.iter()),
            MapStorage::General(g) => MapValuesIter::General(g.entries.iter()),
        }
    }

    #[inline]
    pub fn clone_entries(&self) -> Vec<(super::MapKey, Value)> {
        match &self.storage {
            MapStorage::Shaped { shape, values } => shape
                .keys
                .iter()
                .cloned()
                .map(super::MapKey::Str)
                .zip(values.iter().cloned())
                .collect(),
            MapStorage::General(g) => g.entries.clone(),
        }
    }

    #[inline]
    pub fn clone_values(&self) -> Vec<Value> {
        match &self.storage {
            MapStorage::Shaped { values, .. } => values.clone(),
            MapStorage::General(g) => g.entries.iter().map(|(_, v)| v.clone()).collect(),
        }
    }

    #[inline]
    pub fn has_non_scalar_values(&self) -> bool {
        self.iter_values().any(|v| !is_non_recursive_scalar(v))
    }

    #[inline]
    pub fn heap_bytes(&self) -> usize {
        let cold_bytes = self
            .cold
            .as_deref()
            .map(|c| {
                std::mem::size_of::<MapColdMeta>()
                    + c.dense_sso_i64
                        .as_ref()
                        .map_or(0, |v| v.capacity() * std::mem::size_of::<DenseSsoI64Slot>())
            })
            .unwrap_or(0);
        let stor_bytes = match &self.storage {
            MapStorage::Shaped { values, .. } => values.capacity() * std::mem::size_of::<Value>(),
            MapStorage::General(g) => {
                std::mem::size_of::<GeneralMapStorage>()
                    + g.entries.capacity() * std::mem::size_of::<(super::MapKey, Value)>()
                    + g.slots.capacity() * std::mem::size_of::<(u32, u32)>()
            }
        };
        cold_bytes + stor_bytes
    }

    pub(crate) fn take_values_for_drop(&mut self, out: &mut Vec<Value>) {
        match &mut self.storage {
            MapStorage::Shaped { values, .. } => {
                out.extend(std::mem::take(values));
            }
            MapStorage::General(g) => {
                out.extend(std::mem::take(&mut g.entries).into_iter().map(|(_, v)| v));
            }
        }
    }

    pub fn gc_clear_entries(&mut self) {
        if let Some(ref mut cold) = self.cold {
            cold.dense_sso_i64 = None;
        }
        match &mut self.storage {
            MapStorage::Shaped { shape, values } => {
                values.clear();
                *shape = root_map_shape();
            }
            MapStorage::General(g) => {
                g.entries.clear();
                g.slots.clear();
            }
        }
        self.generation = self.generation.wrapping_add(1);
    }

    pub fn reset_from_entries(&mut self, entries: Vec<(super::MapKey, Value)>) {
        self.storage = Self::build_storage(entries);
        if let Some(ref mut cold) = self.cold {
            cold.dense_sso_i64 = None;
            cold.frozen = None;
        }
        self.generation = self.generation.wrapping_add(1);
    }

    /// Re-synchronize internal index structures and bump `generation` after
    /// external in-place mutation.
    pub fn sync_index(&mut self) {
        if let Some(ref mut cold) = self.cold {
            cold.dense_sso_i64 = None;
            cold.frozen = None;
        }
        self.generation = self.generation.wrapping_add(1);
        if let MapStorage::General(g) = &mut self.storage {
            if g.entries.len() <= SMALL_MAP_MAX {
                g.slots.clear();
                for (i, (k, _)) in g.entries.iter().enumerate() {
                    let h = super::fx_hash_map_key(k);
                    g.small_hashes[i] = h;
                    g.small_tags[i] = map_tag(h);
                }
            } else {
                g.rebuild_slots();
            }
        }
    }

    fn demote_to_general(&mut self) -> &mut GeneralMapStorage {
        if !matches!(self.storage, MapStorage::General(_)) {
            let old = std::mem::replace(
                &mut self.storage,
                MapStorage::Shaped {
                    shape: root_map_shape(),
                    values: Vec::new(),
                },
            );
            let gen = match old {
                MapStorage::Shaped { shape, values } => {
                    Box::new(GeneralMapStorage::from_shape_and_values(&shape, values))
                }
                MapStorage::General(g) => g,
            };
            self.storage = MapStorage::General(gen);
        }
        match &mut self.storage {
            MapStorage::General(g) => g,
            _ => unreachable!(),
        }
    }

    fn try_demote_to_general(&mut self, extra: usize) -> Result<&mut GeneralMapStorage, String> {
        if !matches!(self.storage, MapStorage::General(_)) {
            let cur_len = self.len();
            let new_len = cur_len
                .checked_add(extra)
                .ok_or_else(|| "out of memory: map size overflow".to_string())?;
            let entry_bytes = new_len
                .checked_mul(std::mem::size_of::<(super::MapKey, Value)>())
                .ok_or_else(|| "out of memory: map allocation overflow".to_string())?;
            crate::budget::check_alloc_fast(
                entry_bytes.saturating_add(std::mem::size_of::<GeneralMapStorage>()),
            )?;
            let mut vec = Vec::new();
            vec.try_reserve(new_len)
                .map_err(|_| "out of memory: map allocation failed".to_string())?;
            let old = std::mem::replace(
                &mut self.storage,
                MapStorage::Shaped {
                    shape: root_map_shape(),
                    values: Vec::new(),
                },
            );
            let (small_tags, small_hashes) = match old {
                MapStorage::Shaped { shape, values } => {
                    let mut sh = [0u64; SMALL_MAP_MAX];
                    let n = shape.hashes.len().min(SMALL_MAP_MAX);
                    sh[..n].copy_from_slice(&shape.hashes[..n]);
                    vec.extend(
                        shape
                            .keys
                            .iter()
                            .cloned()
                            .map(super::MapKey::Str)
                            .zip(values),
                    );
                    (shape.small_tags, sh)
                }
                MapStorage::General(g) => {
                    self.storage = MapStorage::General(g);
                    return match &mut self.storage {
                        MapStorage::General(g) => Ok(g),
                        _ => unreachable!(),
                    };
                }
            };
            self.storage = MapStorage::General(Box::new(GeneralMapStorage {
                entries: vec,
                small_tags,
                small_hashes,
                slots: Vec::new(),
            }));
        } else if extra > 0 {
            if let MapStorage::General(ref mut g) = self.storage {
                if g.entries.len() == g.entries.capacity() {
                    g.try_reserve_entries(extra)?;
                }
            }
        }
        match &mut self.storage {
            MapStorage::General(g) => Ok(g),
            _ => unreachable!(),
        }
    }

    #[inline]
    pub fn needs_track_for(&mut self, v: &Value) -> bool {
        if !self.gc_tracked
            && (!is_non_recursive_scalar(v)
                || (self.len() >= 256 && crate::budget::active_mem_cap_mb() > 0))
        {
            self.gc_tracked = true;
            true
        } else {
            false
        }
    }

    /// Insert or update a parsed string-keyed entry while populating a freshly checked-out map.
    #[inline]
    pub fn set_parsed_str_entry(&mut self, key: super::KeyStr, tag: u8, value: Value) {
        let h = super::fxhash::fx_hash_bytes(key.as_bytes());
        match &mut self.storage {
            MapStorage::Shaped { shape, values } => {
                if let Some(idx) = shape.find_str_bytes_with_hash(key.as_bytes(), h) {
                    values[idx] = value;
                    return;
                }
                if values.len() < SMALL_MAP_MAX {
                    if let Some(next) = shape.transition(key.clone(), h) {
                        *shape = next;
                        values.push(value);
                        return;
                    }
                }
                let g = self.demote_to_general();
                let mk = super::MapKey::Str(key);
                if g.entries.len() == SMALL_MAP_MAX {
                    g.entries.push((mk, value));
                    g.rebuild_slots();
                } else {
                    g.set_key(mk, value);
                }
            }
            MapStorage::General(g) => {
                let len = g.entries.len();
                if len <= SMALL_MAP_MAX {
                    for i in 0..len {
                        if g.small_tags[i] == tag && g.small_hashes[i] == h {
                            if let super::MapKey::Str(existing) = &g.entries[i].0 {
                                if existing == &key {
                                    g.entries[i].1 = value;
                                    return;
                                }
                            }
                        }
                    }
                    if len < SMALL_MAP_MAX {
                        g.small_tags[len] = tag;
                        g.small_hashes[len] = h;
                    }
                    g.entries.push((super::MapKey::Str(key), value));
                    return;
                }
                let mk = super::MapKey::Str(key);
                if let Some(pos) = g.entries.iter().position(|(k, _)| k == &mk) {
                    g.entries[pos].1 = value;
                } else {
                    g.entries.push((mk, value));
                }
            }
        }
    }

    /// Fast path for `set_parsed_str_entry` using a per-object 64-bit `(tag & 63)` bloom mask
    /// to skip duplicate-key checks when keys have distinct tag bits.
    #[inline]
    pub fn set_parsed_str_entry_masked(
        &mut self,
        key: super::KeyStr,
        tag: u8,
        value: Value,
        seen_mask: &mut u64,
    ) {
        let bit = 1u64 << (tag & 63);
        if let MapStorage::Shaped { shape, values } = &mut self.storage {
            if values.len() < SMALL_MAP_MAX && (*seen_mask & bit) == 0 {
                *seen_mask |= bit;
                let h = super::fxhash::fx_hash_bytes(key.as_bytes());
                if let Some(next) = shape.transition(key.clone(), h) {
                    *shape = next;
                    values.push(value);
                    return;
                }
            }
        } else if let MapStorage::General(g) = &mut self.storage {
            let len = g.entries.len();
            if len < SMALL_MAP_MAX && (*seen_mask & bit) == 0 {
                *seen_mask |= bit;
                let h = super::fxhash::fx_hash_bytes(key.as_bytes());
                g.small_tags[len] = tag;
                g.small_hashes[len] = h;
                g.entries.push((super::MapKey::Str(key), value));
                return;
            }
        }
        self.set_parsed_str_entry(key, tag, value);
    }

    /// Finalize open-addressed index when a parsed map exceeded `SMALL_MAP_MAX`.
    #[inline]
    pub fn finalize_parsed(&mut self) {
        if let Some(ref mut cold) = self.cold {
            cold.dense_sso_i64 = None;
        }
        if let MapStorage::General(g) = &mut self.storage {
            if g.entries.len() > SMALL_MAP_MAX {
                g.rebuild_slots();
            }
        }
    }

    /// Invalidate cached dense views and bump generation. Called on every
    /// value or structural mutation.
    #[inline]
    fn bump_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(ref mut cold) = self.cold {
            cold.dense_sso_i64 = None;
        }
    }

    /// Build or return an open-addressed table for `<= 15`-byte string keys -> `i64`
    /// values, returning `(slots_ptr, mask)`. Returns `None` if any entry has a
    /// non-string key, key length `> 15`, or non-int value.
    pub fn ensure_dense_sso_i64(&mut self) -> Option<(*const DenseSsoI64Slot, usize)> {
        let needs_build = self
            .cold
            .as_deref()
            .and_then(|c| c.dense_sso_i64.as_ref())
            .is_none();
        if needs_build {
            for (k, v) in self.iter_entries() {
                let MapKeyRef::Str(ks) = k else {
                    return None;
                };
                if ks.as_bytes().len() > 15 || !matches!(v, Value::Int(_)) {
                    return None;
                }
            }
            let cap = (self.len().saturating_mul(2)).next_power_of_two().max(8);
            let mask = cap - 1;
            let mut slots = vec![
                DenseSsoI64Slot {
                    tag: 0,
                    payload: 0,
                    val: 0,
                };
                cap
            ];
            for (k, v) in self.iter_entries() {
                let (MapKeyRef::Str(ks), Value::Int(n)) = (k, v) else {
                    unreachable!("validated all entries above");
                };
                let v2 = crate::value::ValueV2::from_sso_bytes(ks.as_bytes());
                let h = (v2.tag ^ v2.payload).wrapping_mul(0x517c_c1b7_2722_0a95);
                let mut pos = (((h >> 32) ^ h) as usize) & mask;
                loop {
                    let s = &mut slots[pos];
                    if s.tag == 0 || (s.tag == v2.tag && s.payload == v2.payload) {
                        *s = DenseSsoI64Slot {
                            tag: v2.tag,
                            payload: v2.payload,
                            val: *n,
                        };
                        break;
                    }
                    pos = (pos + 1) & mask;
                }
            }
            self.cold.get_or_insert_with(Default::default).dense_sso_i64 = Some(slots);
        }
        self.cold
            .as_deref()
            .and_then(|c| c.dense_sso_i64.as_ref())
            .map(|v| (v.as_ptr(), v.len() - 1))
    }

    /// Build a **module namespace**: the exported names of an imported module.
    pub fn namespace(
        entries: Vec<(super::MapKey, Value)>,
        frozen: super::FxHashSet<super::MapKey>,
    ) -> MapData {
        Self::named_namespace(None, entries, frozen)
    }

    /// Build a **module namespace** carrying its import alias name for clearer
    /// missing-member diagnostics (`module '<name>' has no public function …`, LB-25).
    pub fn named_namespace(
        name: Option<String>,
        entries: Vec<(super::MapKey, Value)>,
        frozen: super::FxHashSet<super::MapKey>,
    ) -> MapData {
        let mut m = MapData::from_entries(entries);
        m.namespace = true;
        let frozen_box = if frozen.is_empty() {
            None
        } else {
            Some(Box::new(frozen))
        };
        if name.is_some() || frozen_box.is_some() {
            m.cold = Some(Box::new(MapColdMeta {
                namespace_name: name,
                frozen: frozen_box,
                dense_sso_i64: None,
            }));
        }
        m
    }

    /// Whether a key may not be rebound (a `public const` export).
    #[inline]
    pub fn is_frozen(&self, k: &super::MapKey) -> bool {
        self.cold
            .as_deref()
            .and_then(|c| c.frozen.as_ref())
            .is_some_and(|f| f.contains(k))
    }

    /// The error a mutation of this map must produce, or `None` when the
    /// mutation is allowed.
    pub fn mutation_error(&self, k: Option<&super::MapKey>, what: &str) -> Option<String> {
        if self.enum_variant {
            return Some(match k {
                Some(k) => format!(
                    "enum variant is immutable: cannot {} '{}'",
                    what,
                    k.display()
                ),
                None => "enum variant is immutable".to_string(),
            });
        }
        if !self.namespace {
            return None;
        }
        match k {
            Some(k) if self.is_frozen(k) => Some(format!(
                "cannot assign to constant '{}' (it is a public const of the module)",
                k.display()
            )),
            Some(_) => Some(format!(
                "module namespace is read-only: cannot {} '{}'",
                what,
                k.map(|k| k.display()).unwrap_or_default()
            )),
            None => Some("module namespace is read-only".to_string()),
        }
    }

    #[inline]
    pub fn find(&self, k: &super::MapKey) -> Option<usize> {
        match &self.storage {
            MapStorage::Shaped { shape, .. } => match k {
                super::MapKey::Str(s) => {
                    let h = super::fxhash::fx_hash_bytes(s.as_bytes());
                    shape.find_str_bytes_with_hash(s.as_bytes(), h)
                }
                _ => None,
            },
            MapStorage::General(g) => g.find(k),
        }
    }

    /// Zero-allocation lookup for raw UTF-8 key bytes returning a direct value borrow.
    #[inline(always)]
    pub fn get_str_bytes_with_hash(&self, s: &[u8], h: u64) -> Option<&Value> {
        match &self.storage {
            MapStorage::Shaped { shape, values } => {
                let idx = shape.find_str_bytes_with_hash(s, h)?;
                values.get(idx)
            }
            MapStorage::General(g) => g.get_str_bytes_with_hash(s, h),
        }
    }

    #[inline]
    pub fn get_str_with_hash(&self, s: &str, h: u64) -> Option<&Value> {
        self.get_str_bytes_with_hash(s.as_bytes(), h)
    }

    #[inline]
    pub fn get_str_bytes(&self, s: &[u8]) -> Option<&Value> {
        self.get_str_bytes_with_hash(s, super::fxhash::fx_hash_bytes(s))
    }

    #[inline]
    pub fn get_str(&self, s: &str) -> Option<&Value> {
        self.get_str_bytes(s.as_bytes())
    }

    /// Zero-allocation lookup for string keys using a caller-provided hash.
    #[inline]
    pub fn find_str_with_hash(&self, s: &str, h: u64) -> Option<usize> {
        self.find_str_bytes_with_hash(s.as_bytes(), h)
    }

    /// Zero-allocation lookup for raw UTF-8 key bytes using a caller-provided hash.
    #[inline]
    pub fn find_str_bytes_with_hash(&self, s: &[u8], h: u64) -> Option<usize> {
        match &self.storage {
            MapStorage::Shaped { shape, .. } => shape.find_str_bytes_with_hash(s, h),
            MapStorage::General(g) => g.find_str_bytes_with_hash(s, h),
        }
    }

    /// Zero-allocation lookup for string keys (Track 3 RT-3).
    #[inline]
    pub fn find_str(&self, s: &str) -> Option<usize> {
        self.find_str_bytes(s.as_bytes())
    }

    /// Zero-allocation lookup for raw UTF-8 key bytes.
    #[inline]
    pub fn find_str_bytes(&self, s: &[u8]) -> Option<usize> {
        self.find_str_bytes_with_hash(s, super::fxhash::fx_hash_bytes(s))
    }

    /// Zero-allocation lookup for integer keys using `fx_hash_i64`.
    #[inline]
    pub fn find_int(&self, k: i64) -> Option<usize> {
        match &self.storage {
            MapStorage::Shaped { .. } => None,
            MapStorage::General(g) => g.find_int(k),
        }
    }

    #[inline]
    pub fn get_int(&self, k: i64) -> Option<&Value> {
        match &self.storage {
            MapStorage::Shaped { .. } => None,
            MapStorage::General(g) => g.find_int(k).map(|i| &g.entries[i].1),
        }
    }

    pub(crate) fn clear_for_pool(&mut self, out: &mut Vec<Value>) -> bool {
        if self.gc_tracked || self.namespace || self.has_frozen() {
            return false;
        }
        let cap_ok = match &self.storage {
            MapStorage::Shaped { values, .. } => values.capacity() <= 32,
            MapStorage::General(g) => g.entries.capacity() <= 32,
        };
        if !cap_ok {
            return false;
        }
        match &mut self.storage {
            MapStorage::Shaped { shape, values } => {
                if values.iter().all(is_non_recursive_scalar) {
                    values.clear();
                } else {
                    for v in values.drain(..) {
                        if !is_non_recursive_scalar(&v) {
                            out.push(v);
                        }
                    }
                }
                *shape = root_map_shape();
            }
            MapStorage::General(g) => {
                for (_, v) in g.entries.drain(..) {
                    if !is_non_recursive_scalar(&v) {
                        out.push(v);
                    }
                }
                self.storage = MapStorage::Shaped {
                    shape: root_map_shape(),
                    values: Vec::with_capacity(4),
                };
            }
        }
        self.cold = None;
        self.enum_variant = false;
        self.generation = 0;
        true
    }

    /// Reserve capacity for `extra` additional map entries under configured
    /// memory/allocation caps.
    #[inline]
    pub fn try_reserve_entries(&mut self, extra: usize) -> Result<(), String> {
        match &mut self.storage {
            MapStorage::Shaped { values, .. } => try_reserve_values(values, extra),
            MapStorage::General(g) => g.try_reserve_entries(extra),
        }
    }

    /// Insert or update `(k, val)` while enforcing memory/allocation caps on growth.
    #[inline]
    pub fn try_set_int(&mut self, k: i64, val: Value) -> Result<(), String> {
        self.try_set_key(super::MapKey::Int(k), val)
    }

    /// Insert or update a string key `(s, val)` without interning on update hits.
    #[inline]
    pub fn try_set_str_fast(&mut self, s: &str, val: Value) -> Result<(), String> {
        let h = super::fxhash::fx_hash_str(s);
        let raw = s.as_bytes();
        let self_addr = self as *const _ as usize;
        crate::value::gc::insert_child_barrier(self_addr, &val);
        match &mut self.storage {
            MapStorage::Shaped { shape, values } => {
                if let Some(i) = shape.find_str_bytes_with_hash(raw, h) {
                    crate::value::gc::drop_child_barrier(&values[i]);
                    self.generation = self.generation.wrapping_add(1);
                    if let Some(ref mut cold) = self.cold {
                        cold.dense_sso_i64 = None;
                    }
                    values[i] = val;
                    return Ok(());
                }
                if values.len() < SMALL_MAP_MAX {
                    try_reserve_values(values, 1)?;
                    let ks = super::intern_key_with_hash(s, h);
                    if let Some(next) = shape.transition(ks, h) {
                        *shape = next;
                        values.push(val);
                        self.bump_generation();
                        return Ok(());
                    }
                }
                let g = self.try_demote_to_general(1)?;
                g.try_set_str_fast(s, h, val)?;
                self.bump_generation();
                Ok(())
            }
            MapStorage::General(g) => {
                g.try_set_str_fast(s, h, val)?;
                self.bump_generation();
                Ok(())
            }
        }
    }

    /// Insert or update `(k, val)` while enforcing memory/allocation caps on growth.
    #[inline]
    pub fn try_set_key(&mut self, k: super::MapKey, val: Value) -> Result<(), String> {
        let self_addr = self as *const _ as usize;
        crate::value::gc::insert_child_barrier(self_addr, &val);
        match k {
            super::MapKey::Str(ks) => {
                let h = super::fxhash::fx_hash_bytes(ks.as_bytes());
                match &mut self.storage {
                    MapStorage::Shaped { shape, values } => {
                        if let Some(i) = shape.find_str_bytes_with_hash(ks.as_bytes(), h) {
                            crate::value::gc::drop_child_barrier(&values[i]);
                            self.generation = self.generation.wrapping_add(1);
                            if let Some(ref mut cold) = self.cold {
                                cold.dense_sso_i64 = None;
                            }
                            values[i] = val;
                            return Ok(());
                        }
                        if values.len() < SMALL_MAP_MAX {
                            try_reserve_values(values, 1)?;
                            let ks = match ks {
                                super::KeyStr::Thin(ref t) if t.len() <= 64 => {
                                    super::intern_key_from_thin(t, h)
                                }
                                other => other,
                            };
                            if let Some(next) = shape.transition(ks.clone(), h) {
                                *shape = next;
                                values.push(val);
                                self.bump_generation();
                                return Ok(());
                            }
                            let g = self.try_demote_to_general(1)?;
                            g.try_set_key(super::MapKey::Str(ks), val)?;
                            self.bump_generation();
                            return Ok(());
                        }
                        let g = self.try_demote_to_general(1)?;
                        g.try_set_key(super::MapKey::Str(ks), val)?;
                        self.bump_generation();
                        Ok(())
                    }
                    MapStorage::General(g) => {
                        g.try_set_key(super::MapKey::Str(ks), val)?;
                        self.bump_generation();
                        Ok(())
                    }
                }
            }
            other => {
                let g = self.try_demote_to_general(1)?;
                g.try_set_key(other, val)?;
                self.bump_generation();
                Ok(())
            }
        }
    }

    #[inline]
    pub fn set_key(&mut self, k: super::MapKey, val: Value) {
        self.bump_generation();
        let self_addr = self as *const _ as usize;
        crate::value::gc::insert_child_barrier(self_addr, &val);
        match k {
            super::MapKey::Str(ks) => {
                let h = super::fxhash::fx_hash_bytes(ks.as_bytes());
                match &mut self.storage {
                    MapStorage::Shaped { shape, values } => {
                        if let Some(i) = shape.find_str_bytes_with_hash(ks.as_bytes(), h) {
                            crate::value::gc::drop_child_barrier(&values[i]);
                            values[i] = val;
                            return;
                        }
                        if values.len() < SMALL_MAP_MAX {
                            let ks = match ks {
                                super::KeyStr::Thin(ref t) if t.len() <= 64 => {
                                    super::intern_key_from_thin(t, h)
                                }
                                other => other,
                            };
                            if let Some(next) = shape.transition(ks.clone(), h) {
                                *shape = next;
                                values.push(val);
                                return;
                            }
                            let g = self.demote_to_general();
                            g.set_key(super::MapKey::Str(ks), val);
                            return;
                        }
                        let g = self.demote_to_general();
                        g.set_key(super::MapKey::Str(ks), val);
                    }
                    MapStorage::General(g) => {
                        g.set_key(super::MapKey::Str(ks), val);
                    }
                }
            }
            other => {
                let g = self.demote_to_general();
                g.set_key(other, val);
            }
        }
    }

    /// Remove entry `i` (preserving insertion order of remaining entries) and
    /// update the backing index. Demotes `Shaped` maps to `General`.
    pub fn remove_at(&mut self, _k: &super::MapKey, i: usize) -> Value {
        let g = self.demote_to_general();
        let v = g.remove_at(i);
        crate::value::gc::drop_child_barrier(&v);
        self.bump_generation();
        v
    }

    pub fn method(&mut self, name: &str, args: &[Value]) -> Result<Value, String> {
        match name {
            "len" => {
                want(name, args, 0)?;
                Ok(Value::Int(self.len() as i64))
            }
            "is_empty" => {
                want(name, args, 0)?;
                Ok(Value::Bool(self.is_empty()))
            }
            "clear" => {
                want(name, args, 0)?;
                if let Some(e) = self.mutation_error(None, "clear") {
                    return Err(e);
                }
                match &mut self.storage {
                    MapStorage::Shaped { shape, values } => {
                        values.clear();
                        *shape = root_map_shape();
                    }
                    MapStorage::General(g) => {
                        g.entries.clear();
                        g.slots.clear();
                    }
                }
                self.bump_generation();
                Ok(Value::Null)
            }
            "set" => {
                want(name, args, 2)?;
                let k = as_key(&args[0])?;
                if let Some(e) = self.mutation_error(Some(&k), "assign") {
                    return Err(e);
                }
                self.try_set_key(k, args[1].clone())?;
                Ok(Value::Null)
            }
            "get" => {
                want(name, args, 1)?;
                let k = as_key(&args[0])?;
                match self.find(&k) {
                    Some(i) => Ok(self.get_value_at(i).unwrap().clone()),
                    None => Err(super::missing_map_key_key(&k)),
                }
            }
            "remove" | "delete" => {
                want(name, args, 1)?;
                let k = as_key(&args[0])?;
                if let Some(e) = self.mutation_error(Some(&k), name) {
                    return Err(e);
                }
                match self.find(&k) {
                    Some(i) => Ok(self.remove_at(&k, i)),
                    None => Err(super::missing_map_key_key(&k)),
                }
            }
            "has" => {
                want(name, args, 1)?;
                let k = as_key(&args[0])?;
                Ok(Value::Bool(self.find(&k).is_some()))
            }
            "items" => {
                want(name, args, 0)?;
                Ok(Value::List(new_ref(VecData::from_items(
                    self.iter_entries()
                        .map(|(k, v)| {
                            Value::Tuple(new_ref(crate::value::TupleData(vec![
                                k.to_value(),
                                v.clone(),
                            ])))
                        })
                        .collect(),
                ))))
            }
            "contains" => {
                want(name, args, 1)?;
                let k = as_key(&args[0])?;
                Ok(Value::Bool(self.find(&k).is_some()))
            }
            "keys" => {
                want(name, args, 0)?;
                Ok(Value::List(new_ref(VecData::from_items(
                    self.iter_entries().map(|(k, _)| k.to_value()).collect(),
                ))))
            }
            "values" => {
                want(name, args, 0)?;
                Ok(map_values_iter_out(self.iter_values()))
            }
            "clone" => {
                want(name, args, 0)?;
                let mut cloned = MapData::from_entries(
                    self.iter_entries()
                        .map(|(k, v)| (k.to_owned_key(), deep_clone(v)))
                        .collect(),
                );
                cloned.enum_variant = self.enum_variant;
                Ok(Value::Map(new_ref(cloned)))
            }
            "__spid3r_seal_enum" => {
                want(name, args, 0)?;
                if self.namespace {
                    return Err("cannot seal module namespace as enum variant".to_string());
                }
                self.enum_variant = true;
                Ok(Value::Null)
            }
            "__spid3r_is_enum" => {
                want(name, args, 1)?;
                if !self.enum_variant || self.namespace {
                    return Ok(Value::Bool(false));
                }
                let expected = match &args[0] {
                    Value::Str(s) => s.as_ref(),
                    _ => return Ok(Value::Bool(false)),
                };
                let matched = self.find_str("__tag").is_some_and(|i| {
                    matches!(self.get_value_at(i), Some(Value::Str(t)) if t.as_ref() == expected)
                });
                Ok(Value::Bool(matched))
            }
            _ => Err(unknown(name, "map")),
        }
    }
}

pub fn is_builtin_map_method(name: &str) -> bool {
    matches!(
        name,
        "get"
            | "set"
            | "remove"
            | "delete"
            | "has"
            | "items"
            | "contains"
            | "keys"
            | "values"
            | "clone"
            | "len"
            | "is_empty"
            | "clear"
            | "__spid3r_seal_enum"
            | "__spid3r_is_enum"
    )
}

/// `map.values()` list built from a values slice snapshot (used after unlocking `MapData`).
pub fn map_values_slice_out(values: &[Value]) -> Value {
    Value::List(new_ref(VecData::from_items(
        values.iter().map(deep_clone).collect(),
    )))
}

#[inline]
fn map_values_iter_out<'a>(it: MapValuesIter<'a>) -> Value {
    Value::List(new_ref(VecData::from_items(it.map(deep_clone).collect())))
}

pub(crate) const MAP_POOL_CAP: usize = 4096;
pub(crate) const LIST_POOL_CAP: usize = 512;

thread_local! {
    static MAP_POOL: std::cell::RefCell<Vec<crate::value::Ref<MapData>>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static LIST_POOL: std::cell::RefCell<Vec<crate::value::Ref<VecData>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Borrow both thread-local untracked container pools once for a parse or drop call.
/// Uses `try_with` so iterative teardown (`Drop`) triggered during thread exit
/// / TLS destruction never panics with `AccessError` (`R9-9`).
#[inline]
pub fn with_container_pools<R>(
    f: impl FnOnce(&mut Vec<crate::value::Ref<MapData>>, &mut Vec<crate::value::Ref<VecData>>) -> R,
) -> R {
    let mut f = Some(f);
    let mut fb_m = Vec::new();
    let mut fb_l = Vec::new();
    if let Ok(res) = MAP_POOL.try_with(|mcell| {
        if let Ok(res) = LIST_POOL.try_with(|lcell| {
            let mut mg = mcell.try_borrow_mut();
            let mut lg = lcell.try_borrow_mut();
            let mp = match &mut mg {
                Ok(v) => &mut **v,
                Err(_) => &mut fb_m,
            };
            let lp = match &mut lg {
                Ok(v) => &mut **v,
                Err(_) => &mut fb_l,
            };
            (f.take().unwrap())(mp, lp)
        }) {
            return res;
        }
        let mut mg = mcell.try_borrow_mut();
        let mp = match &mut mg {
            Ok(v) => &mut **v,
            Err(_) => &mut fb_m,
        };
        (f.take().unwrap())(mp, &mut fb_l)
    }) {
        return res;
    }
    if let Ok(res) = LIST_POOL.try_with(|lcell| {
        let mut lg = lcell.try_borrow_mut();
        let lp = match &mut lg {
            Ok(v) => &mut **v,
            Err(_) => &mut fb_l,
        };
        (f.take().unwrap())(&mut fb_m, lp)
    }) {
        return res;
    }
    (f.take().unwrap())(&mut fb_m, &mut fb_l)
}

/// Clear this thread's recycled container pools before thread exit so pooled
/// values drop cleanly while all TLS slots are still alive (`R9-9`).
pub fn clear_thread_local_pools() {
    let _ = MAP_POOL.try_with(|cell| {
        if let Ok(mut pool) = cell.try_borrow_mut() {
            pool.clear();
            pool.shrink_to_fit();
        }
    });
    let _ = LIST_POOL.try_with(|cell| {
        if let Ok(mut pool) = cell.try_borrow_mut() {
            pool.clear();
            pool.shrink_to_fit();
        }
    });
}

/// Pop a uniquely-owned untracked `MapData` `Arc` directly from `pool` (or allocate one).
#[inline]
pub fn pop_pooled_map_arc(
    pool: &mut Vec<crate::value::Ref<MapData>>,
) -> crate::value::Ref<MapData> {
    pool.pop().unwrap_or_else(|| {
        crate::value::new_untracked_ref(MapData::from_entries_untracked(
            Vec::with_capacity(4),
            [0; SMALL_MAP_MAX],
        ))
    })
}

/// Discard partial entries on a failed pooled-map parse and return `arc` to `pool` if eligible.
pub fn recycle_aborted_map_arc(
    pool: &mut Vec<crate::value::Ref<MapData>>,
    mut arc: crate::value::Ref<MapData>,
) {
    let mut can_push = false;
    if let Some(fm) = std::sync::Arc::get_mut(&mut arc) {
        let d = fm.get_mut().unwrap_or_else(|e| e.into_inner());
        let mut work = Vec::new();
        match &mut d.storage {
            MapStorage::Shaped { shape, values } => {
                if !values.iter().all(is_non_recursive_scalar) {
                    for v in values.drain(..) {
                        if !is_non_recursive_scalar(&v) {
                            work.push(v);
                        }
                    }
                } else {
                    values.clear();
                }
                *shape = root_map_shape();
                can_push = values.capacity() <= 32;
            }
            MapStorage::General(g) => {
                if !g.entries.iter().all(|(_, v)| is_non_recursive_scalar(v)) {
                    for (_, v) in g.entries.drain(..) {
                        if !is_non_recursive_scalar(&v) {
                            work.push(v);
                        }
                    }
                } else {
                    g.entries.clear();
                }
                can_push = g.entries.capacity() <= 32;
                if can_push {
                    d.storage = MapStorage::Shaped {
                        shape: root_map_shape(),
                        values: Vec::with_capacity(4),
                    };
                }
            }
        }
        if !work.is_empty() {
            super::drop_iteratively(work);
        }
        d.cold = None;
        d.namespace = false;
        d.enum_variant = false;
        d.gc_tracked = false;
        d.generation = 0;
        can_push = can_push && pool.len() < effective_map_pool_cap();
        if can_push {
            fm.reset_owner_tid();
        }
    }
    if can_push {
        pool.push(arc);
    }
}

/// Pop a uniquely-owned untracked `VecData` `Arc` directly from `pool` (or allocate one).
#[inline]
pub fn pop_pooled_list_arc(
    pool: &mut Vec<crate::value::Ref<VecData>>,
) -> crate::value::Ref<VecData> {
    pool.pop()
        .unwrap_or_else(|| crate::value::new_untracked_ref(VecData::new_untracked()))
}

/// Discard partial items on a failed pooled-list parse and return `arc` to `pool` if eligible.
pub fn recycle_aborted_list_arc(
    pool: &mut Vec<crate::value::Ref<VecData>>,
    mut arc: crate::value::Ref<VecData>,
) {
    let mut can_push = false;
    if let Some(fm) = std::sync::Arc::get_mut(&mut arc) {
        let d = fm.get_mut().unwrap_or_else(|e| e.into_inner());
        let mut work = Vec::new();
        can_push = d.clear_for_pool(&mut work);
        if !work.is_empty() {
            super::drop_iteratively(work);
        }
        d.gc_tracked = false;
        if can_push {
            can_push = pool.len() < effective_list_pool_cap();
        }
        if can_push {
            fm.reset_owner_tid();
        }
    }
    if can_push {
        pool.push(arc);
    }
}

#[inline]
fn effective_map_pool_cap() -> usize {
    if crate::value::is_multithreaded() {
        256
    } else {
        MAP_POOL_CAP
    }
}

#[inline]
fn effective_list_pool_cap() -> usize {
    LIST_POOL_CAP
}

#[inline]
pub fn push_pooled_map(arc: crate::value::Ref<MapData>) {
    let cap = effective_map_pool_cap();
    let _ = MAP_POOL.try_with(|cell| {
        if let Ok(mut pool) = cell.try_borrow_mut() {
            if pool.len() < cap {
                pool.push(arc);
            }
        }
    });
}

#[inline]
pub fn push_pooled_list(arc: crate::value::Ref<VecData>) {
    let cap = effective_list_pool_cap();
    let _ = LIST_POOL.try_with(|cell| {
        if let Ok(mut pool) = cell.try_borrow_mut() {
            if pool.len() < cap {
                pool.push(arc);
            }
        }
    });
}

/// Check out a recycled untracked `MapData` `Arc` and its pre-allocated `entries` buffer.
#[inline]
pub fn checkout_pooled_map() -> (crate::value::Ref<MapData>, Vec<(super::MapKey, Value)>) {
    let pooled = MAP_POOL
        .try_with(|cell| cell.try_borrow_mut().ok().and_then(|mut p| p.pop()))
        .ok()
        .flatten();
    if let Some(mut arc) = pooled {
        if let Some(fm) = std::sync::Arc::get_mut(&mut arc) {
            fm.reset_owner_tid();
            let d = fm.get_mut().unwrap_or_else(|e| e.into_inner());
            let entries = match &mut d.storage {
                MapStorage::General(g) => std::mem::take(&mut g.entries),
                MapStorage::Shaped { .. } => Vec::with_capacity(4),
            };
            d.storage = MapStorage::Shaped {
                shape: root_map_shape(),
                values: Vec::new(),
            };
            return (arc, entries);
        }
    }
    (
        crate::value::new_untracked_ref(MapData::from_entries_untracked(
            Vec::new(),
            [0; SMALL_MAP_MAX],
        )),
        Vec::with_capacity(4),
    )
}

/// Populate `arc` with parsed entries and return `Value::Map(arc)`.
#[inline]
pub fn commit_pooled_map(
    mut arc: crate::value::Ref<MapData>,
    entries: Vec<(super::MapKey, Value)>,
    small_tags: [u8; SMALL_MAP_MAX],
) -> Value {
    let _ = small_tags;
    if let Some(fm) = std::sync::Arc::get_mut(&mut arc) {
        let d = fm.get_mut().unwrap_or_else(|e| e.into_inner());
        *d = MapData::from_entries_untracked(entries, small_tags);
        return Value::Map(arc);
    }
    Value::Map(crate::value::new_untracked_ref(
        MapData::from_entries_untracked(entries, small_tags),
    ))
}

/// Return a checked-out map and discard partial entries on parse failure.
pub fn return_pooled_map(
    mut arc: crate::value::Ref<MapData>,
    mut entries: Vec<(super::MapKey, Value)>,
) {
    if !entries.iter().all(|(_, v)| is_non_recursive_scalar(v)) {
        let mut work = Vec::new();
        for (_, v) in entries.drain(..) {
            if !is_non_recursive_scalar(&v) {
                work.push(v);
            }
        }
        if !work.is_empty() {
            super::drop_iteratively(work);
        }
    } else {
        entries.clear();
    }
    if entries.capacity() <= 32 {
        if let Some(fm) = std::sync::Arc::get_mut(&mut arc) {
            fm.reset_owner_tid();
            let d = fm.get_mut().unwrap_or_else(|e| e.into_inner());
            d.storage = MapStorage::Shaped {
                shape: root_map_shape(),
                values: Vec::with_capacity(entries.capacity().min(SMALL_MAP_MAX)),
            };
            d.cold = None;
            d.namespace = false;
            d.enum_variant = false;
            d.gc_tracked = false;
            d.generation = 0;
            push_pooled_map(arc);
        }
    }
}

/// Check out a recycled untracked `VecData` `Arc` and its pre-allocated `items` buffer.
#[inline]
pub fn checkout_pooled_list() -> (crate::value::Ref<VecData>, Vec<Value>) {
    let pooled = LIST_POOL
        .try_with(|cell| cell.try_borrow_mut().ok().and_then(|mut p| p.pop()))
        .ok()
        .flatten();
    if let Some(mut arc) = pooled {
        if let Some(fm) = std::sync::Arc::get_mut(&mut arc) {
            fm.reset_owner_tid();
            let d = fm.get_mut().unwrap_or_else(|e| e.into_inner());
            let items = if let VecStorage::Any(ref mut v) = d.storage {
                std::mem::take(v)
            } else {
                Vec::with_capacity(8)
            };
            d.storage = VecStorage::Empty;
            return (arc, items);
        }
    }
    (
        crate::value::new_untracked_ref(VecData::new_untracked()),
        Vec::with_capacity(8),
    )
}

/// Populate `arc` with parsed items and return `Value::List(arc)`.
#[inline]
pub fn commit_pooled_list(mut arc: crate::value::Ref<VecData>, items: Vec<Value>) -> Value {
    if let Some(fm) = std::sync::Arc::get_mut(&mut arc) {
        let d = fm.get_mut().unwrap_or_else(|e| e.into_inner());
        d.storage = VecData::classify_storage(items);
        d.shape_gen = 0;
        d.data_gen = 0;
        d.gc_tracked = false;
        return Value::List(arc);
    }
    Value::List(crate::value::new_untracked_ref(
        VecData::from_items_untracked(items),
    ))
}

/// Return a checked-out list and discard partial items on parse failure.
pub fn return_pooled_list(mut arc: crate::value::Ref<VecData>, mut items: Vec<Value>) {
    if !items.iter().all(is_non_recursive_scalar) {
        let mut work = Vec::new();
        for v in items.drain(..) {
            if !is_non_recursive_scalar(&v) {
                work.push(v);
            }
        }
        if !work.is_empty() {
            super::drop_iteratively(work);
        }
    } else {
        items.clear();
    }
    if items.capacity() <= 4096 {
        if let Some(fm) = std::sync::Arc::get_mut(&mut arc) {
            fm.reset_owner_tid();
            let d = fm.get_mut().unwrap_or_else(|e| e.into_inner());
            d.storage = if items.capacity() > 0 {
                VecStorage::Any(items)
            } else {
                VecStorage::Empty
            };
            d.shape_gen = 0;
            d.data_gen = 0;
            d.gc_tracked = false;
            push_pooled_list(arc);
        }
    }
}

/// Transitively register `root` and any reachable untracked JSON-parsed containers
/// with the cycle GC. Each mutex lock is dropped before visiting child cells.
pub fn track_reachable_untracked(root: &Value) {
    if is_non_recursive_scalar(root) {
        return;
    }
    let mut stack = vec![root.clone()];
    while let Some(v) = stack.pop() {
        match v {
            Value::List(d) | Value::VecDyn(d) => {
                let extra = {
                    let mut g = crate::value::lock_ref(&d);
                    if g.gc_tracked {
                        None
                    } else {
                        let children: Vec<Value> = g
                            .as_any_slice()
                            .map(|items| {
                                items
                                    .iter()
                                    .filter(|x| !is_non_recursive_scalar(x))
                                    .cloned()
                                    .collect()
                            })
                            .unwrap_or_default();
                        if children.is_empty() {
                            // Out-degree 0: scalar-only leaf list cannot form or hold a cycle;
                            // `needs_track_for` will promote it if a container is ever inserted.
                            None
                        } else {
                            g.gc_tracked = true;
                            Some(children)
                        }
                    }
                };
                if let Some(children) = extra {
                    crate::value::gc::track(d);
                    stack.extend(children);
                }
            }
            Value::Map(m) => {
                let extra = {
                    let mut g = crate::value::lock_ref(&m);
                    if g.gc_tracked {
                        None
                    } else {
                        let children: Vec<Value> = g
                            .iter_values()
                            .filter(|x| !is_non_recursive_scalar(x))
                            .cloned()
                            .collect();
                        if children.is_empty() {
                            // Out-degree 0: scalar-only leaf map cannot form or hold a cycle.
                            None
                        } else {
                            g.gc_tracked = true;
                            Some(children)
                        }
                    }
                };
                if let Some(children) = extra {
                    crate::value::gc::track(m);
                    stack.extend(children);
                }
            }
            Value::Set(s) => {
                let extra = {
                    let mut g = crate::value::lock_ref(&s);
                    if g.gc_tracked {
                        None
                    } else {
                        let children: Vec<Value> = g
                            .items
                            .iter()
                            .filter(|x| !is_non_recursive_scalar(x))
                            .cloned()
                            .collect();
                        if children.is_empty() {
                            None
                        } else {
                            g.gc_tracked = true;
                            Some(children)
                        }
                    }
                };
                if let Some(children) = extra {
                    crate::value::gc::track(s);
                    stack.extend(children);
                }
            }
            // OptionData / ResultData are immutable and exclusively built via
            // Value::some / Value::ok / Value::err, which already track any
            // non-scalar inner container on construction; no untracked
            // container can hide inside them.
            _ => {}
        }
    }
}

/// Ensure a non-scalar container inserted into another container is GC-tracked
/// if it contains any non-scalar children (scalar-only leaves have out-degree 0
/// and cannot participate in reference cycles).
#[inline]
pub fn track_if_untracked(val: &Value) {
    match val {
        Value::List(d) | Value::VecDyn(d) => {
            let needs = if let Some(g) = d.try_borrow_single_thread() {
                !g.gc_tracked && g.has_non_scalar_items()
            } else {
                let g = crate::value::lock_ref(d);
                !g.gc_tracked && g.has_non_scalar_items()
            };
            if needs {
                track_reachable_untracked(val);
            }
        }
        Value::Map(m) => {
            let needs = if let Some(g) = m.try_borrow_single_thread() {
                !g.gc_tracked && g.has_non_scalar_values()
            } else {
                let g = crate::value::lock_ref(m);
                !g.gc_tracked && g.has_non_scalar_values()
            };
            if needs {
                track_reachable_untracked(val);
            }
        }
        Value::Set(s) => {
            let needs = if let Some(g) = s.try_borrow_single_thread() {
                !g.gc_tracked && g.items.iter().any(|x| !is_non_recursive_scalar(x))
            } else {
                let g = crate::value::lock_ref(s);
                !g.gc_tracked && g.items.iter().any(|x| !is_non_recursive_scalar(x))
            };
            if needs {
                track_reachable_untracked(val);
            }
        }
        // OptionData / ResultData are immutable and track their non-scalar
        // inner value at construction (`Value::some` / `Value::ok` /
        // `Value::err`). Skipping them here keeps nested Option/Result
        // construction strictly O(1) instead of O(N^2).
        _ => {}
    }
}

// --------------------------------------------------------------------- set

/// Canonical non-zero hash for `SetData` scalar open-addressed index (`Int`, `Str`, `Bool` only).
/// `Float` is excluded because ±0.0 and `2.0 == 2` cross-equality would
/// require canonicalizing numeric values across types; `has_float` triggers
/// Canonical element equality for `Set` membership (`BUG-019`):
/// matches `values_equal` except all `NaN` floats are treated as equal so
/// `NaN` cannot be inserted repeatedly or become unremovable.
#[inline]
fn set_elem_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Float(x), Value::Float(y)) if x.is_nan() && y.is_nan() => true,
        _ => values_equal(a, b),
    }
}

/// linear fallback when querying `Int` against a set containing `Float`s.
#[inline]
fn scalar_set_hash(v: &Value) -> Option<u64> {
    use std::hash::Hasher;
    let mut h = super::FxHasher::default();
    let raw = match v {
        Value::Int(i) => {
            h.write_u8(1);
            h.write_u64(*i as u64);
            h.finish()
        }
        Value::Str(s) => {
            h.write_u8(2);
            h.write(s.as_bytes());
            h.finish()
        }
        Value::Bool(b) => {
            h.write_u8(3);
            h.write_u8(*b as u8);
            h.finish()
        }
        Value::Float(f) if f.is_nan() => {
            h.write_u8(4);
            h.finish()
        }
        _ => return None,
    };
    // Reserve 0 in `SetData::hashes` for non-scalar entries.
    Some(raw | ((raw == 0) as u64))
}

const SET_EMPTY_SLOT: u32 = u32::MAX;

/// Unique membership, insertion order kept for display and iteration.
/// Uses a flat power-of-two open-addressed index (`SH-3`) with zero per-entry
/// `Vec` heap allocations.
#[derive(Debug, Default)]
pub struct SetData {
    pub items: Vec<Value>,
    /// Flat open-addressed table mapping hash slots -> indices into `items`
    /// (`SET_EMPTY_SLOT` for unoccupied slots).
    table: Vec<u32>,
    /// Cached non-zero scalar hashes parallel to `items` (`0` for non-scalar items).
    hashes: Vec<u64>,
    has_float: bool,
    pub gc_tracked: bool,
}

impl Drop for SetData {
    fn drop(&mut self) {
        // F4/A-17: iterative teardown through the shared helper.
        super::drop_iteratively(std::mem::take(&mut self.items));
    }
}

impl SetData {
    pub fn from_items(items: Vec<Value>) -> SetData {
        Self::from_items_with_track(items, true)
    }

    #[inline]
    pub fn from_items_untracked(items: Vec<Value>) -> SetData {
        Self::from_items_with_track(items, false)
    }

    fn from_items_with_track(items: Vec<Value>, gc_tracked: bool) -> SetData {
        let cap = items.len();
        let mut s = SetData {
            items: Vec::with_capacity(cap),
            table: Vec::new(),
            hashes: Vec::with_capacity(cap),
            has_float: false,
            gc_tracked,
        };
        if cap > 0 {
            let table_cap = ((cap * 10) / 7 + 1).next_power_of_two().max(16);
            s.table.resize(table_cap, SET_EMPTY_SLOT);
        }
        for item in items {
            s.push_unchecked(item);
        }
        s
    }

    #[inline]
    pub fn needs_track_for(&mut self, v: &Value) -> bool {
        if !self.gc_tracked
            && (!is_non_recursive_scalar(v)
                || (self.items.len() >= 256 && crate::budget::active_mem_cap_mb() > 0))
        {
            self.gc_tracked = true;
            true
        } else {
            false
        }
    }

    #[inline]
    fn rebuild_table(&mut self, new_cap: usize) {
        debug_assert!(new_cap.is_power_of_two());
        self.table.clear();
        self.table.resize(new_cap, SET_EMPTY_SLOT);
        let mask = new_cap - 1;
        for (idx, &h) in self.hashes.iter().enumerate() {
            if h == 0 {
                continue;
            }
            let mut slot = (h as usize) & mask;
            while self.table[slot] != SET_EMPTY_SLOT {
                slot = (slot + 1) & mask;
            }
            self.table[slot] = idx as u32;
        }
    }

    #[inline]
    fn insert_hash_slot(&mut self, idx: usize, h: u64) {
        if h == 0 || idx >= SET_EMPTY_SLOT as usize {
            return;
        }
        let need_grow = self.table.is_empty() || (self.items.len() * 10) >= (self.table.len() * 7);
        if need_grow {
            let new_cap = (self.table.len().saturating_mul(2)).max(16);
            self.rebuild_table(new_cap);
            return;
        }
        let mask = self.table.len() - 1;
        let mut slot = (h as usize) & mask;
        while self.table[slot] != SET_EMPTY_SLOT {
            slot = (slot + 1) & mask;
        }
        self.table[slot] = idx as u32;
    }

    pub(crate) fn push_unchecked(&mut self, v: Value) {
        let idx = self.items.len();
        if matches!(v, Value::Float(_)) {
            self.has_float = true;
        }
        let h = scalar_set_hash(&v).unwrap_or(0);
        self.items.push(v);
        self.hashes.push(h);
        if h != 0 {
            self.insert_hash_slot(idx, h);
        }
    }

    pub(crate) fn remove_at(&mut self, i: usize) {
        let removed = self.items.remove(i);
        crate::value::gc::drop_child_barrier(&removed);
        self.hashes.remove(i);
        if matches!(removed, Value::Float(_)) {
            self.has_float = self.items.iter().any(|x| matches!(x, Value::Float(_)));
        }
        if !self.table.is_empty() {
            let cap = self.table.len();
            self.rebuild_table(cap);
        }
    }

    #[inline]
    pub fn find(&self, v: &Value) -> Option<usize> {
        if let Some(h) = scalar_set_hash(v) {
            if !self.table.is_empty() {
                let mask = self.table.len() - 1;
                let mut slot = (h as usize) & mask;
                loop {
                    let entry = self.table[slot];
                    if entry == SET_EMPTY_SLOT {
                        break;
                    }
                    let idx = entry as usize;
                    if self.hashes[idx] == h && set_elem_eq(&self.items[idx], v) {
                        return Some(idx);
                    }
                    slot = (slot + 1) & mask;
                }
            }
            if !(matches!(v, Value::Int(_)) && self.has_float) {
                return None;
            }
        }
        self.items.iter().position(|x| set_elem_eq(x, v))
    }

    /// Zero-allocation string membership probe matching `scalar_set_hash(&Value::Str)`.
    #[inline]
    pub fn contains_str_bytes(&self, raw: &[u8]) -> bool {
        if self.table.is_empty() {
            return self
                .items
                .iter()
                .any(|x| matches!(x, Value::Str(s) if s.as_bytes() == raw));
        }
        use std::hash::Hasher;
        let mut h = super::FxHasher::default();
        h.write_u8(2);
        h.write(raw);
        let h_raw = h.finish();
        let hash = h_raw | ((h_raw == 0) as u64);
        let mask = self.table.len() - 1;
        let mut slot = (hash as usize) & mask;
        loop {
            let entry = self.table[slot];
            if entry == SET_EMPTY_SLOT {
                return false;
            }
            let idx = entry as usize;
            if self.hashes[idx] == hash {
                if let Value::Str(s) = &self.items[idx] {
                    if s.as_bytes() == raw {
                        return true;
                    }
                }
            }
            slot = (slot + 1) & mask;
        }
    }

    pub fn method(&mut self, name: &str, args: &[Value]) -> Result<Value, String> {
        let self_addr = self as *const _ as usize;
        match name {
            "len" => {
                want(name, args, 0)?;
                Ok(Value::Int(self.items.len() as i64))
            }
            "is_empty" => {
                want(name, args, 0)?;
                Ok(Value::Bool(self.items.is_empty()))
            }
            "clear" => {
                want(name, args, 0)?;
                for old in self.items.iter() {
                    crate::value::gc::drop_child_barrier(old);
                }
                self.items.clear();
                self.table.clear();
                self.hashes.clear();
                self.has_float = false;
                Ok(Value::Null)
            }
            "push" | "add" => {
                want(name, args, 1)?;
                if self.find(&args[0]).is_none() {
                    if self.items.len() == self.items.capacity() {
                        let per_item = std::mem::size_of::<Value>() + 32;
                        let bytes = self
                            .items
                            .len()
                            .checked_add(1)
                            .and_then(|n| n.checked_mul(per_item))
                            .ok_or_else(|| "out of memory: set allocation overflow".to_string())?;
                        crate::budget::check_alloc_fast(bytes)?;
                        self.items
                            .try_reserve(1)
                            .map_err(|_| "out of memory: set allocation failed".to_string())?;
                    }
                    crate::value::gc::insert_child_barrier(self_addr, &args[0]);
                    self.push_unchecked(args[0].clone());
                }
                Ok(Value::Null)
            }
            "remove" => {
                want(name, args, 1)?;
                match self.find(&args[0]) {
                    Some(i) => {
                        self.remove_at(i);
                        Ok(Value::Null)
                    }
                    None => Err("value not in set".to_string()),
                }
            }
            "contains" => {
                want(name, args, 1)?;
                Ok(Value::Bool(self.find(&args[0]).is_some()))
            }
            "union" => {
                want(name, args, 1)?;
                let other_items = as_set(&args[0])?.items.clone();
                set_op(name, self.items.clone(), other_items)
            }
            "intersection" | "intersect" => {
                want(name, args, 1)?;
                let other_items = as_set(&args[0])?.items.clone();
                set_op(name, self.items.clone(), other_items)
            }
            "difference" => {
                want(name, args, 1)?;
                let other_items = as_set(&args[0])?.items.clone();
                set_op(name, self.items.clone(), other_items)
            }
            "is_subset" => {
                want(name, args, 1)?;
                let other_items = as_set(&args[0])?.items.clone();
                set_op(name, self.items.clone(), other_items)
            }
            "is_superset" => {
                want(name, args, 1)?;
                let other_items = as_set(&args[0])?.items.clone();
                set_op(name, self.items.clone(), other_items)
            }
            "to_list" => {
                want(name, args, 0)?;
                Ok(make_list(self.items.iter().map(deep_clone).collect()))
            }
            "clone" => {
                want(name, args, 0)?;
                Ok(Value::Set(make_set_ref(SetData::from_items_untracked(
                    self.items.iter().map(deep_clone).collect(),
                ))))
            }
            _ => Err(unknown(name, "set")),
        }
    }
}

/// Set algebra over item snapshots. The old `union`/`intersection`/
/// `difference` arms ran `values_equal` while holding both the receiver's
/// mutex (method dispatch) and the argument's (`as_set` guard); with sets that
/// reference each other the comparison re-locked both and hung forever
/// (audit F3/p03). Callers clone `items` under the locks and run this helper
/// with no lock held, so `values_equal`/`deep_clone` may re-lock freely.
pub fn set_op(op: &str, self_items: Vec<Value>, other_items: Vec<Value>) -> Result<Value, String> {
    match op {
        "union" => {
            let mut s = SetData::from_items(self_items);
            for v in other_items.iter() {
                if s.find(v).is_none() {
                    s.push_unchecked(deep_clone(v));
                }
            }
            Ok(Value::Set(make_set_ref(s)))
        }
        "intersection" | "intersect" => {
            let other = SetData::from_items_untracked(other_items);
            let items: Vec<Value> = self_items
                .iter()
                .filter(|v| other.find(v).is_some())
                .map(deep_clone)
                .collect();
            Ok(Value::Set(make_set_ref(SetData::from_items_untracked(
                items,
            ))))
        }
        "difference" => {
            let other = SetData::from_items_untracked(other_items);
            let items: Vec<Value> = self_items
                .iter()
                .filter(|v| other.find(v).is_none())
                .map(deep_clone)
                .collect();
            Ok(Value::Set(make_set_ref(SetData::from_items_untracked(
                items,
            ))))
        }
        "is_subset" => {
            let other = SetData::from_items(other_items);
            let res = self_items.iter().all(|x| other.find(x).is_some());
            Ok(Value::Bool(res))
        }
        "is_superset" => {
            let lhs = SetData::from_items(self_items);
            let res = other_items.iter().all(|y| lhs.find(y).is_some());
            Ok(Value::Bool(res))
        }
        _ => Err(unknown(op, "set")),
    }
}

fn as_set(v: &Value) -> Result<crate::value::FastMutexGuard<'_, SetData>, String> {
    match v {
        Value::Set(d) => Ok(d.lock().unwrap()),
        other => Err(format!("expected a set, found {}", super::type_name(other))),
    }
}

pub fn as_key(v: &Value) -> Result<super::MapKey, String> {
    super::as_map_key(v)
}

// ------------------------------------------------------------------ helpers

pub fn want(name: &str, args: &[Value], n: usize) -> Result<(), String> {
    if args.len() == n {
        Ok(())
    } else {
        Err(format!(
            "{} expects {} argument(s), got {}",
            name,
            n,
            args.len()
        ))
    }
}

pub fn unknown(name: &str, ty: &str) -> String {
    format!("unknown method '{}' on {}", name, ty)
}

pub fn want_index(v: &Value, who: &str) -> Result<usize, String> {
    match v {
        Value::Int(i) if *i >= 0 => Ok(*i as usize),
        // Report the VALUE, not its type: "found int" for `-1` told the reader
        // nothing.
        Value::Int(i) => Err(format!("{} must not be negative, found {}", who, i)),
        other => Err(format!(
            "{} expects an integer index, found {}",
            who,
            super::type_name(other)
        )),
    }
}

/// Resolve an optional slice bound (`xs[a..b]`, `xs[..b]`, `xs[a..]`, `xs[..]`),
/// accepting `null` as `default`, clamping out-of-bounds values, and mapping
/// negative indices from the end of `len`.
pub fn resolve_opt_slice_bound(
    v: &Value,
    len: usize,
    default: usize,
    who: &str,
) -> Result<usize, String> {
    match v {
        Value::Null => Ok(default),
        Value::Int(i) => {
            if *i >= 0 {
                Ok((*i as usize).min(len))
            } else {
                Ok(len.saturating_sub(i.unsigned_abs() as usize))
            }
        }
        other => Err(format!(
            "{} expects int or null, found {}",
            who,
            super::type_name(other)
        )),
    }
}

/// Resolve an index for `obj[i]`, allowing Python-style negative indices:
/// `-1` is the last element, `-len` the first.
///
/// Only the `[]` operator accepts these; method arguments (`remove`, `insert`,
/// `slice`) stay non-negative, because they take an index *and* a length in a
/// different order and the asymmetry would be worse than the inconsistency.
pub fn resolve_index(v: &Value, len: usize, who: &str) -> Result<usize, String> {
    let raw = match v {
        Value::Int(i) => *i,
        other => {
            return Err(format!(
                "{} expects an integer index, found {}",
                who,
                super::type_name(other)
            ))
        }
    };
    let resolved = if raw < 0 { raw + len as i64 } else { raw };
    if resolved < 0 || resolved as usize >= len {
        // Report the index the user wrote, so `xs[-5]` on a 3-element list says
        // -5 rather than -2.
        return Err(format!("index {} out of bounds for length {}", raw, len));
    }
    Ok(resolved as usize)
}

pub fn want_num(v: &Value, who: &str) -> Result<f64, String> {
    match v {
        Value::Int(i) => Ok(*i as f64),
        Value::Float(f) => Ok(*f),
        other => Err(format!(
            "{} expects a number, found {}",
            who,
            super::type_name(other)
        )),
    }
}

pub fn want_int(v: &Value, who: &str) -> Result<i64, String> {
    match v {
        Value::Int(i) => Ok(*i),
        other => Err(format!(
            "{} expects an int, found {}",
            who,
            super::type_name(other)
        )),
    }
}

pub fn want_str(v: &Value, who: &str) -> Result<String, String> {
    match v {
        Value::Str(s) => Ok(s.to_string()),
        other => Err(format!(
            "{} expects a string, found {}",
            who,
            super::type_name(other)
        )),
    }
}

/// Total order for numbers and strings. Booleans and nulls are not ordered
/// against other types; sorting or tree insertion of mixed values errors.
/// Mixed Int/Float comparisons use the shared exact helper (VM-05/VM-06).
pub fn value_cmp(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => Some(x.cmp(y)),
        (Value::Int(_), Value::Float(_))
        | (Value::Float(_), Value::Int(_))
        | (Value::Float(_), Value::Float(_)) => crate::value::cmp_numeric(a, b),
        (Value::Str(x), Value::Str(y)) => Some(x.cmp(y)),
        _ => None,
    }
}

/// A *total* order over the values `sort`/`sorted`/`argsort` accept (all
/// numbers, or all strings). [`value_cmp`] answers `None` for NaN and its
/// callers folded that into `Equal`, which is not a valid sort comparator:
/// NaN equal to everything (and huge ints rounding onto the same f64 as a
/// neighboring float) breaks the transitivity Rust's sort relies on, and it
/// panics the host. Here NaN gets a deterministic slot (after every number),
/// and Int↔Float comparisons are exact in i128.
pub fn natural_cmp(a: &Value, b: &Value) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => x.cmp(y),
        (Value::Float(x), Value::Float(y)) => match (x.is_nan(), y.is_nan()) {
            (true, true) => Equal,
            (true, false) => Greater,
            (false, true) => Less,
            (false, false) => x.partial_cmp(y).unwrap_or(Equal), // only ±0.0
        },
        (Value::Int(x), Value::Float(y)) => int_vs_float_total(*x, *y),
        (Value::Float(x), Value::Int(y)) => int_vs_float_total(*y, *x).reverse(),
        (Value::Str(x), Value::Str(y)) => x.cmp(y),
        // Unreachable: every caller pre-checks all-numbers or all-strings.
        _ => Equal,
    }
}

/// Exact total ordering between an integer and a float: NaN sorts last,
/// infinities compare by sign, integral floats compare in i128 (never
/// rounding the integer through f64), and non-integral floats compare
/// sign-exactly via `x as f64`. Delegates the exact math to the shared
/// `value::cmp_int_float` helper (VM-05/VM-06); only the NaN placement
/// differs from relational comparison.
fn int_vs_float_total(x: i64, y: f64) -> std::cmp::Ordering {
    crate::value::cmp_int_float(x, y).unwrap_or(std::cmp::Ordering::Less)
}

pub fn heap_less(a: &Value, b: &Value) -> Result<bool, String> {
    match value_cmp(a, b) {
        Some(o) => Ok(o == std::cmp::Ordering::Less),
        None => Err("values are not comparable".to_string()),
    }
}

/// Interpret what a user comparator (`sort_by`'s argument) returned.
///
/// A comparator may answer either a `bool` (`true` means "`a` is less than
/// `b`", so `false` means greater-or-equal and is normalized to `Greater`) or
/// a number (negative → less, `0` → equal, positive → greater). A NaN has no
/// order at all, so it is reported rather than silently folded into `Equal`.
pub fn comparator_ordering(meth: &str, v: &Value) -> Result<std::cmp::Ordering, String> {
    match v {
        Value::Bool(true) => Ok(std::cmp::Ordering::Less),
        Value::Bool(false) => Ok(std::cmp::Ordering::Greater),
        Value::Int(i) => Ok(i.cmp(&0)),
        Value::Float(f) => f
            .partial_cmp(&0.0)
            .ok_or_else(|| format!("{}: comparator returned NaN, which has no order", meth)),
        other => Err(format!(
            "{}: comparator must return a bool, int, or float, found {}",
            meth,
            super::type_name(other)
        )),
    }
}

/// Stable bottom-up merge sort over `order`, a permutation of the indices
/// into the caller's snapshot. `order` and `scratch` must both be `n` long.
///
/// This is deliberately hand-written: `slice::sort_by` is allowed to panic
/// when the comparator does not implement a total order, and a comparator
/// written in Spid3r can be anything (`fn(a, b) { return a > b; }` is not
/// transitive-safe in combination with `b > a`). A program must get a
/// deterministic result or a clean error — never a host panic (Invariant #3).
///
/// Taking the left run on `Equal` is what makes the sort stable.
pub fn merge_sort_indices<F>(
    order: &mut [usize],
    scratch: &mut [usize],
    cmp: &mut F,
) -> Result<(), String>
where
    F: FnMut(usize, usize) -> Result<std::cmp::Ordering, String>,
{
    let n = order.len();
    let mut width = 1;
    while width < n {
        let mut i = 0;
        while i < n {
            let mid = (i + width).min(n);
            let end = (i + 2 * width).min(n);
            if mid < end {
                let (mut a, mut b) = (i, mid);
                for slot in scratch[i..end].iter_mut() {
                    if a >= mid {
                        // Left run exhausted: the right run is already in order.
                        *slot = order[b];
                        b += 1;
                    } else if b >= end {
                        *slot = order[a];
                        a += 1;
                    } else if cmp(order[a], order[b])? == std::cmp::Ordering::Greater {
                        *slot = order[b];
                        b += 1;
                    } else {
                        *slot = order[a];
                        a += 1;
                    }
                }
            } else {
                // Nothing to merge: carry the lone run through untouched.
                scratch[i..end].copy_from_slice(&order[i..end]);
            }
            i = end;
        }
        order.copy_from_slice(scratch);
        width = width.saturating_mul(2);
    }
    Ok(())
}

/// Reorder `items` by `order` (a permutation of `0..items.len()`).
pub fn permuted(items: &[Value], order: &[usize]) -> Vec<Value> {
    order.iter().map(|&i| items[i].clone()).collect()
}

/// The index permutation that would sort `items` into natural ascending
/// order: the numbers-or-strings rule `list.sort()` enforces, applied to
/// positions instead of values. `argsort()[i]` is the position in the
/// original list of the element that belongs at position `i`.
pub fn argsort_indices(items: &[Value]) -> Result<Vec<usize>, String> {
    let all_num = items
        .iter()
        .all(|v| matches!(v, Value::Int(_) | Value::Float(_)));
    let all_str = items.iter().all(|v| matches!(v, Value::Str(_)));
    if !(all_num || all_str) {
        return Err("cannot sort: values are not all numbers or all strings".to_string());
    }
    let mut order: Vec<usize> = (0..items.len()).collect();
    let mut scratch = vec![0usize; items.len()];
    // The pre-check above guarantees the all-numbers/all-strings domain, where
    // `natural_cmp` is a total order (including NaN and huge int/float mixes).
    merge_sort_indices(&mut order, &mut scratch, &mut |i, j| {
        Ok(natural_cmp(&items[i], &items[j]))
    })?;
    Ok(order)
}

/// Shared: lock a `VecData`-shaped value (list or vec) for read-only use.
pub fn vec_items(v: &Value) -> Result<Vec<Value>, String> {
    match v {
        Value::List(d) | Value::VecDyn(d) => {
            // Snapshot under the lock, deep-clone outside it (audit F3: items
            // can reach the container itself and deep_clone re-locks it).
            let items = d.lock().unwrap().clone_items();
            Ok(items.iter().map(deep_clone).collect())
        }
        other => Err(format!(
            "expected a list, found {}",
            super::type_name(other)
        )),
    }
}

/// Build a `VecData` cell lazily: scalar-only lists stay out of the cycle-GC
/// registry (`gc_tracked: false`) until the first cycle-capable child is inserted
/// (`GC-01`). Large lists (`>= 256` items) register immediately when
/// `runtime.memory_limit_mb` is armed so heap caps stay strict.
#[inline]
pub fn make_list_ref(items: Vec<Value>) -> crate::value::Ref<VecData> {
    let all_scalar = items.iter().all(is_non_recursive_scalar);
    if all_scalar && (items.len() < 256 || crate::budget::active_mem_cap_mb() == 0) {
        crate::value::new_untracked_ref(VecData::from_items_untracked(items))
    } else {
        if !all_scalar {
            for v in &items {
                track_if_untracked(v);
            }
        }
        new_ref(VecData::from_items(items))
    }
}

/// Build a `MapData` cell lazily: scalar-only maps stay out of the cycle-GC
/// registry (`gc_tracked: false`) until the first cycle-capable value is inserted
/// (`GC-01`).
#[inline]
pub fn make_map_ref(entries: Vec<(super::MapKey, Value)>) -> crate::value::Ref<MapData> {
    let all_scalar = entries.iter().all(|(_, v)| is_non_recursive_scalar(v));
    if all_scalar && (entries.len() < 256 || crate::budget::active_mem_cap_mb() == 0) {
        let mut m = MapData::from_entries(entries);
        m.gc_tracked = false;
        crate::value::new_untracked_ref(m)
    } else {
        if !all_scalar {
            for (_, v) in &entries {
                track_if_untracked(v);
            }
        }
        new_ref(MapData::from_entries(entries))
    }
}

/// Build a `SetData` cell lazily: scalar-only sets stay out of the cycle-GC
/// registry (`gc_tracked: false`) until the first cycle-capable element is
/// inserted (`GC-01`).
#[inline]
pub fn make_set_ref(mut s: SetData) -> crate::value::Ref<SetData> {
    let all_scalar = s.items.iter().all(is_non_recursive_scalar);
    if all_scalar && (s.items.len() < 256 || crate::budget::active_mem_cap_mb() == 0) {
        s.gc_tracked = false;
        crate::value::new_untracked_ref(s)
    } else {
        if !all_scalar {
            for v in &s.items {
                track_if_untracked(v);
            }
        }
        s.gc_tracked = true;
        new_ref(s)
    }
}

pub fn make_list(items: Vec<Value>) -> Value {
    Value::List(make_list_ref(items))
}

#[cfg(test)]
mod tests {
    //! Deterministic checks for the snapshot/commit guard (audit A-7): the
    //! concurrent-race versions of these cases live in
    //! `tests/stage2_concurrency.rs`, but those are probabilistic. These drive
    //! the guard directly with a stale snapshot, which is exactly the state a
    //! racing task would produce.

    use super::*;

    fn s(v: &str) -> Value {
        Value::Str(v.into())
    }

    #[test]
    fn set_add_with_a_stale_snapshot_reports_conflict_instead_of_duplicating() {
        let set = new_ref(SetData::default());
        // Snapshot taken by "task A" while the set was empty.
        let stale = set.lock().unwrap().items.clone();
        // "Task B" adds the value first.
        set.lock().unwrap().push_unchecked(s("x"));
        // Task A now tries to commit against its stale snapshot.
        let r = set_detached(&set, stale, "add", &[s("x")]);
        assert!(matches!(r, Err(ref e) if e == CONFLICT), "got {:?}", r);
        assert_eq!(set.lock().unwrap().items.len(), 1, "no duplicate");
    }

    #[test]
    fn set_add_commits_when_the_snapshot_is_still_current() {
        let set = new_ref(SetData::default());
        let snapshot = set.lock().unwrap().items.clone();
        let r = set_detached(&set, snapshot, "add", &[s("x")]);
        assert!(r.is_ok(), "uncontended add must succeed: {:?}", r);
        assert_eq!(set.lock().unwrap().items.len(), 1);
    }

    #[test]
    fn set_remove_with_a_shifted_slot_reports_conflict() {
        let set = new_ref(SetData::from_items(vec![s("a"), s("b")]));
        let stale = set.lock().unwrap().items.clone();
        // A concurrent remove shifts "b" into slot 0.
        set.lock().unwrap().remove_at(0);
        let r = set_detached(&set, stale, "remove", &[s("b")]);
        assert!(
            matches!(r, Err(ref e) if e == CONFLICT),
            "must not remove a different element, got {:?}",
            r
        );
        assert_eq!(set.lock().unwrap().items.len(), 1);
    }

    #[test]
    fn list_remove_with_a_shifted_slot_reports_conflict() {
        let list = new_ref(VecData::from_items(vec![s("a"), s("b")]));
        let stale = list.lock().unwrap().clone_items();
        list.lock().unwrap().insert_item(0, s("z"));
        let r = vec_detached(&list, &stale, "remove", &[s("b")]);
        assert!(matches!(r, Err(ref e) if e == CONFLICT), "got {:?}", r);
        // The original element is still there, untouched.
        assert_eq!(list.lock().unwrap().len(), 3);
    }

    #[test]
    fn vecdata_dense_caches_populate_sync_and_invalidate() {
        let mut v = VecData::from_items(vec![Value::Int(10), Value::Int(20)]);
        let (p0, len0, gen0) = v.ensure_dense_i64().expect("all-int list");
        assert_eq!(len0, 2);
        assert_eq!(gen0, 0);
        // SAFETY: `p0` points to `dense_i64` of length 2 before any mutation.
        assert_eq!(unsafe { std::slice::from_raw_parts(p0, len0) }, &[10, 20]);
        assert!(v.ensure_dense_f64().is_none());

        v.push_item(Value::Int(30));
        let (p1, len1, gen1) = v.ensure_dense_i64().expect("still all-int after push");
        assert_eq!(len1, 3);
        assert!(gen1 > gen0);
        // SAFETY: `p1` points to `dense_i64` of length 3 before any mutation.
        assert_eq!(
            unsafe { std::slice::from_raw_parts(p1, len1) },
            &[10, 20, 30]
        );

        v.set_item(1, Value::Int(99));
        let (p2, len2, gen2) = v.ensure_dense_i64().expect("still all-int after set");
        assert_eq!(len2, 3);
        assert!(gen2 > gen1);
        // SAFETY: `p2` points to `dense_i64` of length 3 before any mutation.
        assert_eq!(
            unsafe { std::slice::from_raw_parts(p2, len2) },
            &[10, 99, 30]
        );

        assert!(matches!(v.pop_item(), Some(Value::Int(30))));
        let (_, len3, gen3) = v.ensure_dense_i64().expect("still all-int after pop");
        assert_eq!(len3, 2);
        assert!(gen3 > gen2);

        // Mixing in a string invalidates dense_i64 and returns None.
        v.push_item(s("mixed"));
        assert!(v.ensure_dense_i64().is_none());

        // Resetting to floats populates dense_f64.
        v.set_items(vec![Value::Float(1.5), Value::Float(2.5)]);
        assert!(v.ensure_dense_i64().is_none());
        let (pf, lf, _) = v.ensure_dense_f64().expect("all-float list");
        assert_eq!(lf, 2);
        // SAFETY: `pf` points to `dense_f64` of length 2.
        assert_eq!(unsafe { std::slice::from_raw_parts(pf, lf) }, &[1.5, 2.5]);

        // Reversal invalidates dense_f64 and recomputes the reversed slice cleanly.
        v.method("reverse", &[]).unwrap();
        let (pf2, lf2, _) = v.ensure_dense_f64().expect("reversed float list");
        // SAFETY: `pf2` points to `dense_f64` of length 2.
        assert_eq!(unsafe { std::slice::from_raw_parts(pf2, lf2) }, &[2.5, 1.5]);

        v.clear_items();
        let (_, lf3, _) = v
            .ensure_dense_f64()
            .expect("empty list has empty dense view");
        assert_eq!(lf3, 0);
    }

    #[test]
    fn p1_vecdata_primary_storage_density_and_transitions() {
        let mut v = VecData::new();
        assert!(matches!(v.storage(), VecStorage::Empty));
        assert_eq!(v.heap_bytes(), 0);
        assert_eq!(v.shape_generation(), 0);

        v.push_item(Value::Int(10));
        v.push_item(Value::Int(20));
        assert!(matches!(v.storage(), VecStorage::Int(_)));
        let cap = v.capacity();
        assert_eq!(v.heap_bytes(), cap * std::mem::size_of::<i64>());
        let shape_before = v.shape_generation();
        let data_before = v.generation();

        // In-place matching-type update bumps data_gen only, keeping shape_gen stable.
        v.set_item(1, Value::Int(42));
        assert!(matches!(v.storage(), VecStorage::Int(_)));
        assert_eq!(v.shape_generation(), shape_before);
        assert!(v.generation() > data_before);
        assert_eq!(v.get_i64(1), Some(42));

        // 1 == 1.0 equality semantics must still hold on VecStorage::Int.
        assert!(matches!(
            v.method("contains", &[Value::Float(42.0)]).unwrap(),
            Value::Bool(true)
        ));
        assert!(matches!(
            v.method("index_of", &[Value::Float(10.0)]).unwrap(),
            Value::Int(0)
        ));

        // Mixing in a non-Int promotes to VecStorage::Any cleanly.
        v.push_item(s("str"));
        assert!(matches!(v.storage(), VecStorage::Any(_)));
        assert!(v.shape_generation() > shape_before);
        assert_eq!(v.len(), 3);
        assert!(matches!(v.get(0), Some(Value::Int(10))));
        assert!(matches!(v.get(1), Some(Value::Int(42))));
        assert!(matches!(v.get(2), Some(Value::Str(ref st)) if st.as_ref() == "str"));

        // Float storage transitions to Any on non-Float, and preserves empty reuse.
        let mut f = VecData::new();
        f.push_item(Value::Float(1.5));
        assert!(matches!(f.storage(), VecStorage::Float(_)));
        assert!(matches!(f.pop_item(), Some(Value::Float(x)) if x == 1.5));
        f.push_item(Value::Int(7));
        assert!(matches!(f.storage(), VecStorage::Int(_)));
    }

    #[test]
    fn mapdata_compact_slots_and_prehashed_find_str() {
        let mut m = MapData::from_entries(Vec::new());
        for i in 0..10 {
            let k = format!("k{i}");
            m.set_key(super::super::MapKey::Str(k.into()), Value::Int(i));
        }
        assert!(!m.has_hash_slots());
        assert_eq!(
            m.find_str_with_hash("k7", super::super::fx_hash_str("k7")),
            Some(7)
        );
        assert_eq!(
            m.find_str_with_hash("missing", super::super::fx_hash_str("missing")),
            None
        );

        for i in 10..64 {
            let k = format!("key_long_{i}");
            m.set_key(super::super::MapKey::Str(k.into()), Value::Int(i * 10));
        }
        assert!(m.has_hash_slots());
        for i in 0..10 {
            let k = format!("k{i}");
            let h = super::super::fx_hash_str(&k);
            let idx = m.find_str_with_hash(&k, h).expect("small key still found");
            assert!(matches!(m.get_value_at(idx), Some(Value::Int(v)) if *v == i));
            assert_eq!(m.find(&super::super::MapKey::Str(k.into())), Some(idx));
        }
        for i in 10..64 {
            let k = format!("key_long_{i}");
            let h = super::super::fx_hash_str(&k);
            let idx = m.find_str_with_hash(&k, h).expect("large key found");
            assert!(matches!(m.get_value_at(idx), Some(Value::Int(v)) if *v == i * 10));
        }
        m.set_key(super::super::MapKey::Str("k3".into()), Value::Int(333));
        assert!(matches!(
            m.get_value_at(m.find_str("k3").unwrap()),
            Some(Value::Int(333))
        ));
        m.remove_at(&super::super::MapKey::Str("key_long_20".into()), 20);
        assert!(m.find_str("key_long_20").is_none());
        assert_eq!(m.find_str_with_hash("k999", 0), None);
    }

    #[test]
    fn p1_mapdata_cold_meta_and_shared_shapes() {
        assert!(std::mem::size_of::<MapData>() <= 72);
        let root_a = MapData::from_entries(Vec::new());
        assert_eq!(root_a.shape_id(), 1);
        assert!(root_a.cold.is_none());

        // 1. Literal, incremental insertion, and JSON-parsed maps share identical Shape IDs.
        let lit = MapData::from_entries(vec![
            (super::super::MapKey::Str("p1_x".into()), Value::Int(10)),
            (super::super::MapKey::Str("p1_y".into()), Value::Int(20)),
        ]);
        let mut inc = MapData::from_entries(Vec::new());
        inc.try_set_str_fast("p1_x", Value::Int(100)).unwrap();
        inc.try_set_str_fast("p1_y", Value::Int(200)).unwrap();
        let mut parsed = MapData::from_entries_untracked(Vec::new(), [0; SMALL_MAP_MAX]);
        let mut seen_mask = 0u64;
        parsed.set_parsed_str_entry_masked(
            super::super::intern_key("p1_x"),
            map_tag(super::super::fx_hash_str("p1_x")),
            Value::Int(1),
            &mut seen_mask,
        );
        parsed.set_parsed_str_entry_masked(
            super::super::intern_key("p1_y"),
            map_tag(super::super::fx_hash_str("p1_y")),
            Value::Int(2),
            &mut seen_mask,
        );
        parsed.finalize_parsed();

        assert!(lit.shape_id() >= 2);
        assert_eq!(lit.shape_id(), inc.shape_id());
        assert_eq!(lit.shape_id(), parsed.shape_id());

        // 2. Updating values bumps generation without altering shape_id.
        let sid_before = inc.shape_id();
        let gen_before = inc.generation;
        inc.try_set_str_fast("p1_x", Value::Int(999)).unwrap();
        assert_eq!(inc.shape_id(), sid_before);
        assert!(inc.generation > gen_before);
        assert!(matches!(inc.get_str("p1_x"), Some(Value::Int(999))));

        // 3. Removal demotes to General (shape_id == 0) while preserving values.
        let idx_x = inc.find_str("p1_x").unwrap();
        inc.remove_at(&super::super::MapKey::Str("p1_x".into()), idx_x);
        assert_eq!(inc.shape_id(), 0);
        assert!(inc.find_str("p1_x").is_none());
        assert!(matches!(inc.get_str("p1_y"), Some(Value::Int(200))));

        // 4. Non-string key demotes cleanly; duplicate keys in from_entries preserve raw len.
        let mut non_str = MapData::from_entries(vec![(
            super::super::MapKey::Str("p1_x".into()),
            Value::Int(1),
        )]);
        assert!(non_str.shape_id() >= 2);
        non_str
            .try_set_key(super::super::MapKey::Int(5), Value::Bool(true))
            .unwrap();
        assert_eq!(non_str.shape_id(), 0);
        assert!(matches!(non_str.get_int(5), Some(Value::Bool(true))));

        let dup = MapData::from_entries(vec![
            (super::super::MapKey::Str("k".into()), Value::Int(1)),
            (super::super::MapKey::Str("k".into()), Value::Int(2)),
        ]);
        assert_eq!(dup.shape_id(), 0);
        assert_eq!(dup.len(), 2);
        assert!(matches!(dup.get_str("k"), Some(Value::Int(2))));

        // 5. Fanout above MAX_SHAPE_TRANSITIONS cleanly falls back to General.
        let base_shape = MapData::from_entries(vec![(
            super::super::MapKey::Str("fanout_root_key".into()),
            Value::Int(0),
        )])
        .shape_id();
        assert!(base_shape >= 2);
        let mut overflowed = false;
        for i in 0..(MAX_SHAPE_TRANSITIONS + 4) {
            let mut probe = MapData::from_entries(vec![(
                super::super::MapKey::Str("fanout_root_key".into()),
                Value::Int(0),
            )]);
            probe
                .try_set_str_fast(&format!("fanout_branch_{i}"), Value::Int(i as i64))
                .unwrap();
            if probe.shape_id() == 0 {
                overflowed = true;
            }
        }
        assert!(overflowed);
    }

    #[test]
    fn mapdata_swar_small_lookup_and_dense_sso_i64_view() {
        let mut m = MapData::from_entries(Vec::new());
        let mut expected_sum = 0i64;
        for i in 0..16i64 {
            let k = format!("k{i}");
            let v = i * 10;
            expected_sum += v;
            m.set_key(super::super::MapKey::Str(k.into()), Value::Int(v));
        }
        for i in 0..16i64 {
            let k = format!("k{i}");
            assert_eq!(m.find_str(&k), Some(i as usize));
        }
        assert_eq!(m.find_str("k16"), None);
        assert_eq!(m.find_str("missing"), None);

        let (ptr, mask) = m.ensure_dense_sso_i64().expect("dense sso i64 view");
        assert!((mask + 1).is_power_of_two());
        // SAFETY: `ensure_dense_sso_i64` returns a slice of `mask + 1` initialized slots valid until `m` mutates.
        let slots = unsafe { std::slice::from_raw_parts(ptr, mask + 1) };
        let non_empty: Vec<&DenseSsoI64Slot> = slots.iter().filter(|s| s.tag != 0).collect();
        assert_eq!(non_empty.len(), 16);
        assert_eq!(non_empty.iter().map(|s| s.val).sum::<i64>(), expected_sum);

        // Mutating an existing key invalidates and rebuilds the dense mirror.
        m.set_key(super::super::MapKey::Str("k0".into()), Value::Int(999));
        let (ptr2, mask2) = m.ensure_dense_sso_i64().expect("rebuilt dense view");
        // SAFETY: `ensure_dense_sso_i64` returns a slice of `mask2 + 1` initialized slots valid until `m` mutates.
        let slots2 = unsafe { std::slice::from_raw_parts(ptr2, mask2 + 1) };
        let non_empty2: Vec<&DenseSsoI64Slot> = slots2.iter().filter(|s| s.tag != 0).collect();
        assert_eq!(non_empty2.len(), 16);
        assert_eq!(
            non_empty2.iter().map(|s| s.val).sum::<i64>(),
            expected_sum + 999
        );

        // Growing above SMALL_MAP_MAX (16) keeps both `find_str` and dense SSO+i64 valid.
        for i in 16..32i64 {
            let k = format!("k{i}");
            m.set_key(super::super::MapKey::Str(k.into()), Value::Int(i));
        }
        for i in 0..32i64 {
            assert!(m.find_str(&format!("k{i}")).is_some());
        }
        let (ptr3, mask3) = m.ensure_dense_sso_i64().expect("dense view at 32 entries");
        // SAFETY: `ensure_dense_sso_i64` returns a slice of `mask3 + 1` initialized slots valid until `m` mutates.
        let slots3 = unsafe { std::slice::from_raw_parts(ptr3, mask3 + 1) };
        assert_eq!(slots3.iter().filter(|s| s.tag != 0).count(), 32);

        // Non-integer values or >15-byte keys disqualify the dense SSO+i64 mirror.
        m.set_key(
            super::super::MapKey::Str("bad".into()),
            Value::Str("nope".into()),
        );
        assert!(m.ensure_dense_sso_i64().is_none());

        let mut long_key_map = MapData::from_entries(Vec::new());
        long_key_map.set_key(
            super::super::MapKey::Str("0123456789abcdef".into()),
            Value::Int(1),
        );
        assert!(long_key_map.ensure_dense_sso_i64().is_none());

        // Pooled map helpers must clear any cached `dense_sso_i64` mirror.
        let (arc, mut entries) = checkout_pooled_map();
        entries.push((super::super::MapKey::Str("a".into()), Value::Int(42)));
        let Value::Map(committed) = commit_pooled_map(arc, entries, [0; SMALL_MAP_MAX]) else {
            panic!("expected Value::Map");
        };
        assert!(crate::value::lock_ref(&committed)
            .ensure_dense_sso_i64()
            .is_some());
        return_pooled_map(committed, Vec::new());
        let (rechecked, _) = checkout_pooled_map();
        assert!(crate::value::lock_ref(&rechecked).cold.is_none());

        let arc2 = crate::value::new_untracked_ref(MapData::from_entries_untracked(
            vec![(super::super::MapKey::Str("x".into()), Value::Int(7))],
            [0; SMALL_MAP_MAX],
        ));
        assert!(crate::value::lock_ref(&arc2)
            .ensure_dense_sso_i64()
            .is_some());
        let mut pool = Vec::new();
        recycle_aborted_map_arc(&mut pool, arc2);
        let popped = pool.pop().expect("pooled map");
        assert!(crate::value::lock_ref(&popped).cold.is_none());
    }

    #[test]
    fn tls_teardown_drop_of_pooled_and_nested_containers_never_panics() {
        // R9-9 regression: spawning threads that hold nested Value::List/Map inside
        // their own TLS alongside populated MAP_POOL/LIST_POOL and exiting without
        // manual clearing must never panic with TLS AccessError regardless of
        // platform TLS destructor order.
        thread_local! {
            static EXTRA_TLS_HOLDER: std::cell::RefCell<Option<Value>> =
                const { std::cell::RefCell::new(None) };
        }
        let mut handles = Vec::new();
        for _ in 0..24 {
            handles.push(std::thread::spawn(|| {
                let (m_arc, mut m_entries) = checkout_pooled_map();
                let (l_arc, mut l_items) = checkout_pooled_list();
                l_items.push(Value::Int(1));
                let inner_list = commit_pooled_list(l_arc, l_items);
                m_entries.push((super::super::MapKey::Str("k".into()), inner_list));
                let outer_map = commit_pooled_map(m_arc, m_entries, [0; SMALL_MAP_MAX]);

                // Populate both pools so both TLS slots have active destructors.
                let (m2, _) = checkout_pooled_map();
                return_pooled_map(m2, Vec::new());
                let (l2, _) = checkout_pooled_list();
                push_pooled_list(l2);

                EXTRA_TLS_HOLDER.with(|h| *h.borrow_mut() = Some(outer_map));
            }));
        }
        for h in handles {
            h.join().expect("thread exit TLS teardown must never panic");
        }
    }

    #[test]
    fn p3_3_map_first_transition_interning_and_small_hashes() {
        let long_key_str = "phase3_interned_map_key_length_28";
        assert!(long_key_str.len() > 15 && long_key_str.len() <= 64);

        let mut m1 = MapData::from_entries(Vec::new());
        let k_thin = super::super::MapKey::Str(super::super::KeyStr::Thin(
            crate::value::ThinArcStr::from(long_key_str),
        ));
        m1.try_set_key(k_thin.clone(), Value::Int(1)).unwrap();
        assert!(matches!(m1.get_str(long_key_str), Some(Value::Int(1))));

        let mut m2 = MapData::from_entries(vec![(k_thin.clone(), Value::Int(2))]);
        assert!(matches!(m2.get_str(long_key_str), Some(Value::Int(2))));

        // Both shaped maps share the exact same shape via lock-free first_transition,
        // and the 33-byte key was canonicalized to KeyStr::Static.
        match (&m1.storage, &m2.storage) {
            (MapStorage::Shaped { shape: s1, .. }, MapStorage::Shaped { shape: s2, .. }) => {
                assert_eq!(s1.id, s2.id);
                assert!(matches!(s1.keys[0], super::super::KeyStr::Static(_)));
            }
            _ => panic!("expected shaped storage for 1-key string map"),
        }

        // Force demotion to GeneralMapStorage via an int key and verify small_hashes.
        m2.try_set_int(42, Value::Int(99)).unwrap();
        assert!(matches!(m2.storage, MapStorage::General(_)));
        assert!(matches!(m2.get_str(long_key_str), Some(Value::Int(2))));
        assert!(matches!(m2.get_int(42), Some(Value::Int(99))));
        let removed_idx = m2.find_str(long_key_str).unwrap();
        assert!(matches!(m2.remove_at(&k_thin, removed_idx), Value::Int(2)));
        assert!(m2.get_str(long_key_str).is_none());
        assert!(matches!(m2.get_int(42), Some(Value::Int(99))));

        // MapData size invariant stays <= 72 bytes.
        assert!(std::mem::size_of::<MapData>() <= 72);
    }

    #[test]
    fn p8_general_map_parsed_entries_and_sync_index_keep_small_hashes() {
        let mut m = MapData::from_entries(Vec::new());
        // Force demotion to GeneralMapStorage while keeping len <= SMALL_MAP_MAX.
        m.demote_to_general();
        assert!(matches!(m.storage, MapStorage::General(_)));

        let mut seen_mask = 0u64;
        let k1 = super::super::KeyStr::from("schema");
        let t1 = map_tag(super::super::fxhash::fx_hash_bytes(k1.as_bytes()));
        m.set_parsed_str_entry_masked(k1.clone(), t1, Value::Int(1), &mut seen_mask);

        let k2 = super::super::KeyStr::from("version");
        let t2 = map_tag(super::super::fxhash::fx_hash_bytes(k2.as_bytes()));
        m.set_parsed_str_entry(k2.clone(), t2, Value::Str("1.7.3".into()));

        assert!(matches!(m.get_str("schema"), Some(Value::Int(1))));
        assert!(matches!(m.get_str("version"), Some(Value::Str(s)) if s.as_str() == "1.7.3"));
        assert_eq!(m.find_str("version"), Some(1));

        // Update existing parsed entry and confirm overwrite rather than duplicate.
        m.set_parsed_str_entry(k2, t2, Value::Str("2.0.0".into()));
        assert_eq!(m.len(), 2);
        assert!(matches!(m.get_str("version"), Some(Value::Str(s)) if s.as_str() == "2.0.0"));

        // Zero small_hashes, call sync_index(), and verify lookups still succeed.
        if let MapStorage::General(g) = &mut m.storage {
            g.small_hashes = [0; SMALL_MAP_MAX];
        }
        m.sync_index();
        assert!(matches!(m.get_str("schema"), Some(Value::Int(1))));
        assert!(matches!(m.get_str("version"), Some(Value::Str(s)) if s.as_str() == "2.0.0"));
        assert_eq!(m.find_str("schema"), Some(0));
    }

    #[test]
    fn bug019_set_dedups_finds_and_removes_nan() {
        let mut s = SetData::default();
        let nan1 = Value::Float(f64::NAN);
        let nan2 = Value::Float(f64::from_bits(0x7ff8_0000_0000_0001));
        assert!(s.find(&nan1).is_none());
        s.push_unchecked(nan1.clone());
        assert_eq!(s.items.len(), 1);
        assert_eq!(s.find(&nan1), Some(0));
        assert_eq!(s.find(&nan2), Some(0));
        s.remove_at(0);
        assert!(s.items.is_empty());
        assert!(s.find(&nan1).is_none());
    }
}
