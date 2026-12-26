//! Collection dispatch: builtin constructors, method calls, string methods,
//! iteration, and length. The interpreter routes every `obj.name(args)` here
//! (except instances, which it dispatches itself).

pub mod fxhash;
pub mod intern;
pub mod misc;
pub mod nodes;
pub mod seq;

pub use fxhash::{
    fx_hash_bytes, fx_hash_i64, fx_hash_map_key, fx_hash_sso_tag_le, fx_hash_str, FxHashMap,
    FxHashSet, FxHasher,
};
pub use intern::{bytes_eq_short, intern_key, intern_key_from_thin, intern_key_with_hash, KeyStr};

use std::collections::VecDeque;
use std::sync::Arc;

use crate::sched::{ChannelData, MutexData, RwLockData};
use crate::value::{deep_clone, new_ref, values_equal, Value};

pub use seq::{
    make_list, resolve_opt_slice_bound, unknown, value_cmp, want, want_index, want_int, want_num,
    want_str,
};

// Re-exported so the structure modules can say `super::x`.
pub use crate::value::{as_map_key, display_value, key_to_value, type_name, MapKey};

// Re-exported so `value` can name the structs directly.
pub(crate) use misc::{
    copy_byte_slice, with_byte_slice, with_byte_slice_mut, with_two_byte_slices,
};
pub use misc::{
    BagData, FixedArrayData, GraphData, HashTableData, HeapData, MatrixData, PrioQueueData,
    RefBoxData, RingData, TrieData, VectorData, WeakMapData,
};
pub use nodes::{BinTreeData, BstData, ListData};
pub use seq::{
    DenseSsoI64Slot, DequeData, MapColdMeta, MapData, MapKeyRef, MapShape, MapStorage, QueueData,
    SetData, StackData, VecData, VecStorage,
};

type DatabaseMethodFn = fn(
    &std::sync::Arc<std::sync::Mutex<crate::stdlib::db::DbData>>,
    &str,
    &[Value],
) -> Result<Value, String>;

static DATABASE_METHOD_HOOK: std::sync::OnceLock<DatabaseMethodFn> = std::sync::OnceLock::new();

/// Register the database method dispatcher when `db` natives are enabled.
pub fn install_database_method_hook(f: DatabaseMethodFn) {
    let _ = DATABASE_METHOD_HOOK.set(f);
}

// -------------------------------------------------------- iterative teardown
//
// A chain of containers (`s = stack(); s.push(s)`, 200k times) is a
// singly-owned chain as far as refcounting is concerned, so the default
// recursive `Drop` walks it on the host stack and aborts the process around
// 10^5 levels (audit A-17: exit 0xC00000FD, "has overflowed its stack").
//
// Every flat container therefore tears down through this one worklist instead
// of recursing. It deliberately understands *every* container variant: the
// three earlier per-type copies each knew only their own type plus `list`, so
// a `stack`/`queue`/`deque` chain slipped past all of them.

/// Move the children of `v` into `out` when `v` is a solely-owned container,
/// leaving that container empty. Any other value — a scalar, a shared cell, a
/// tree, an instance — is dropped here instead.
///
/// Shared cells (`strong_count > 1`) fall back to the normal drop: their
/// recursion depth is bounded by how much aliasing the program created, not by
/// how long the chain is.
pub(crate) fn take_children_pooled(
    v: Value,
    out: &mut Vec<Value>,
    map_pool: &mut Vec<crate::value::Ref<MapData>>,
    list_pool: &mut Vec<crate::value::Ref<VecData>>,
) {
    macro_rules! flat {
        ($arc:expr, $field:ident) => {{
            if let Ok(data) = Arc::try_unwrap($arc) {
                // A poisoned lock still owns its values; recover them.
                let mut d = data.into_inner().unwrap_or_else(|e| e.into_inner());
                out.extend(std::mem::take(&mut d.$field));
            }
        }};
    }
    // Instances are the other realistic deep chain (`class Node { next }`), so
    // their slot vectors are drained iteratively (`TR-1`).
    macro_rules! fields {
        ($arc:expr) => {{
            if let Ok(data) = Arc::try_unwrap($arc) {
                let mut d = data.into_inner().unwrap_or_else(|e| e.into_inner());
                out.extend(std::mem::take(&mut d.slots));
            }
        }};
    }
    match v {
        Value::List(mut a) => {
            if list_pool.len() < seq::LIST_POOL_CAP {
                let mut pooled = false;
                if let Some(fm) = Arc::get_mut(&mut a) {
                    let d = fm.get_mut().unwrap_or_else(|e| e.into_inner());
                    if d.clear_for_pool(out) {
                        if !crate::value::is_single_thread_process() {
                            fm.reset_owner_tid();
                        }
                        pooled = true;
                    }
                }
                if pooled {
                    list_pool.push(a);
                    return;
                }
            }
            if let Ok(data) = Arc::try_unwrap(a) {
                let mut d = data.into_inner().unwrap_or_else(|e| e.into_inner());
                if d.has_non_scalar_items() {
                    out.extend(d.take_items());
                }
            }
        }
        Value::VecDyn(a) => {
            if let Ok(data) = Arc::try_unwrap(a) {
                let mut d = data.into_inner().unwrap_or_else(|e| e.into_inner());
                if d.has_non_scalar_items() {
                    out.extend(d.take_items());
                }
            }
        }
        Value::Stack(a) => flat!(a, items),
        Value::Queue(a) => flat!(a, items),
        Value::Deque(a) => flat!(a, items),
        Value::Set(a) => flat!(a, items),
        Value::Heap(a) => flat!(a, items),
        Value::Ring(a) => flat!(a, items),
        Value::FixedArray(a) => flat!(a, items),
        Value::WeakMap(a) => {
            if let Ok(data) = Arc::try_unwrap(a) {
                let mut d = data.into_inner().unwrap_or_else(|e| e.into_inner());
                for (_, _, v) in std::mem::take(&mut d.entries) {
                    out.push(v);
                }
            }
        }
        Value::Map(mut a) => {
            if map_pool.len() < seq::MAP_POOL_CAP {
                let mut pooled = false;
                if let Some(fm) = Arc::get_mut(&mut a) {
                    let d = fm.get_mut().unwrap_or_else(|e| e.into_inner());
                    if d.clear_for_pool(out) {
                        if !crate::value::is_single_thread_process() {
                            fm.reset_owner_tid();
                        }
                        pooled = true;
                    }
                }
                if pooled {
                    map_pool.push(a);
                    return;
                }
            }
            if let Ok(data) = Arc::try_unwrap(a) {
                let mut d = data.into_inner().unwrap_or_else(|e| e.into_inner());
                d.take_values_for_drop(out);
            }
        }
        Value::Bag(a) => {
            if let Ok(data) = Arc::try_unwrap(a) {
                let mut d = data.into_inner().unwrap_or_else(|e| e.into_inner());
                out.extend(std::mem::take(&mut d.counts).into_iter().map(|(v, _)| v));
            }
        }
        Value::PrioQueue(a) => {
            if let Ok(data) = Arc::try_unwrap(a) {
                let mut d = data.into_inner().unwrap_or_else(|e| e.into_inner());
                out.extend(std::mem::take(&mut d.items).into_iter().map(|it| it.value));
            }
        }
        Value::Graph(a) => flat!(a, nodes),
        Value::HashTable(a) => {
            if let Ok(data) = Arc::try_unwrap(a) {
                let mut d = data.into_inner().unwrap_or_else(|e| e.into_inner());
                for bucket in std::mem::take(&mut d.buckets) {
                    out.extend(bucket.into_iter().map(|(_, v)| v));
                }
            }
        }
        Value::Bst(a) => {
            if let Ok(data) = Arc::try_unwrap(a) {
                let mut d = data.into_inner().unwrap_or_else(|e| e.into_inner());
                d.drain_values(out);
            }
        }
        Value::BinTree(a) => {
            if let Ok(data) = Arc::try_unwrap(a) {
                let mut d = data.into_inner().unwrap_or_else(|e| e.into_inner());
                d.drain_values(out);
            }
        }
        Value::LinkedList(a) | Value::SinglyList(a) | Value::DoublyList(a) => {
            if let Ok(data) = Arc::try_unwrap(a) {
                let mut d = data.into_inner().unwrap_or_else(|e| e.into_inner());
                d.drain_values(out);
            }
        }
        Value::RefBox(a) => {
            if let Ok(data) = Arc::try_unwrap(a) {
                let mut d = data.into_inner().unwrap_or_else(|e| e.into_inner());
                out.push(std::mem::replace(&mut d.value, Value::Null));
            }
        }
        Value::Instance(a) => fields!(a),
        // VM instances hold fields as a slot `Vec` (the class names them), so
        // they drain the whole vector instead of a map's values.
        Value::VInstance(a) => {
            if let Ok(data) = Arc::try_unwrap(a) {
                let mut d = data.into_inner().unwrap_or_else(|e| e.into_inner());
                out.extend(std::mem::take(&mut d.slots));
            }
        }
        Value::CInstance(a) => {
            if let Ok(data) = Arc::try_unwrap(a) {
                let mut d = data.into_inner().unwrap_or_else(|e| e.into_inner());
                out.extend(std::mem::take(&mut d.slots));
            }
        }
        Value::Tuple(a) => {
            if let Ok(items) = Arc::try_unwrap(a) {
                let mut items = items.into_inner().unwrap_or_else(|e| e.into_inner());
                out.append(&mut items.0);
            }
        }
        Value::Option(o) => {
            if let Some(a) = o {
                if let Ok(mut d) = Arc::try_unwrap(a) {
                    out.push(std::mem::replace(&mut d.0, Value::Null));
                }
            }
        }
        Value::Result(a) => {
            if let Ok(mut d) = Arc::try_unwrap(a) {
                let inner = match &mut d.0 {
                    Ok(v) | Err(v) => std::mem::replace(v, Value::Null),
                };
                out.push(inner);
            }
        }
        Value::Channel(a) => {
            if let Ok(ch) = Arc::try_unwrap(a) {
                out.extend(ch.take_all());
            }
        }
        Value::MutexVal(a) => {
            if let Ok(mu) = Arc::try_unwrap(a) {
                let inner = mu.take_value();
                if !crate::value::is_scalar(&inner) {
                    out.push(inner);
                }
            }
        }
        Value::RwLockVal(a) => {
            if let Ok(rw) = Arc::try_unwrap(a) {
                let inner = rw.take_value();
                if !crate::value::is_scalar(&inner) {
                    out.push(inner);
                }
            }
        }
        other => drop(other),
    }
}

/// Drop `items` without recursing through nested containers.
pub(crate) fn drop_iteratively(items: Vec<Value>) {
    let mut work = items;
    seq::with_container_pools(|map_pool, list_pool| {
        while let Some(v) = work.pop() {
            take_children_pooled(v, &mut work, map_pool, list_pool);
        }
    });
}

/// Drop `v`, recycling any uniquely-owned untracked `List` or `Map` nodes back into
/// the thread-local pools using a single borrowed pool guard and iterative teardown.
pub fn recycle_or_drop(v: Value) {
    match v {
        Value::List(_) | Value::Map(_) => {
            let mut work = Vec::new();
            seq::with_container_pools(|map_pool, list_pool| {
                take_children_pooled(v, &mut work, map_pool, list_pool);
                while let Some(item) = work.pop() {
                    take_children_pooled(item, &mut work, map_pool, list_pool);
                }
            });
        }
        other => drop(other),
    }
}

// ------------------------------------------------------------- constructors

pub fn is_constructor(name: &str) -> bool {
    matches!(
        name,
        "list"
            | "vec"
            | "stack"
            | "queue"
            | "deque"
            | "linked_list"
            | "singly_linked_list"
            | "doubly_linked_list"
            | "map"
            | "module_namespace"
            | "set"
            | "tuple"
            | "binary_tree"
            | "bst"
            | "heap"
            | "priority_queue"
            | "graph"
            | "hash_table"
            | "trie"
            | "matrix"
            | "matrix_from_list"
            | "vector"
            | "bytes"
            | "ring_buffer"
            | "bag"
            | "ref"
            | "weak_map"
            | "fixed_array"
            | "channel"
            | "mutex"
            | "rwlock"
            | "atomic_int"
            | "some"
            | "none"
            | "ok"
            | "err"
    )
}

pub fn construct(name: &str, args: Vec<Value>) -> Result<Value, String> {
    match name {
        "list" | "vec" => {
            let d = seq::make_list_ref(args);
            Ok(if name == "list" {
                Value::List(d)
            } else {
                Value::VecDyn(d)
            })
        }
        "stack" => Ok(Value::Stack(new_ref(seq::StackData { items: args }))),
        "queue" => Ok(Value::Queue(new_ref(seq::QueueData {
            items: args.into_iter().collect(),
        }))),
        "deque" => Ok(Value::Deque(new_ref(seq::DequeData {
            items: args.into_iter().collect(),
        }))),
        "linked_list" => {
            let mut d = nodes::ListData::linked();
            for a in args {
                d.push_back(a);
            }
            Ok(nodes::new_list_value(d, false, true))
        }
        "singly_linked_list" => {
            let mut d = nodes::ListData::singly();
            for a in args {
                d.push_back(a);
            }
            Ok(nodes::new_list_value(d, false, false))
        }
        "doubly_linked_list" => {
            let mut d = nodes::ListData::doubly();
            for a in args {
                d.push_back(a);
            }
            Ok(nodes::new_list_value(d, true, true))
        }
        "map" => {
            if !args.len().is_multiple_of(2) {
                return Err(format!(
                    "map expects key, value pairs; got {} arguments",
                    args.len()
                ));
            }
            let mut entries = Vec::new();
            let mut it = args.into_iter();
            while let (Some(k), Some(v)) = (it.next(), it.next()) {
                let key = crate::value::as_map_key(&k)?;
                if let Some(slot) = entries
                    .iter_mut()
                    .find(|(ek, _): &&mut (crate::value::MapKey, Value)| *ek == key)
                {
                    slot.1 = v;
                } else {
                    entries.push((key, v));
                }
            }
            Ok(Value::Map(seq::make_map_ref(entries)))
        }
        "module_namespace" => {
            if !args.len().is_multiple_of(2) {
                return Err(format!(
                    "module_namespace expects key, value pairs; got {} arguments",
                    args.len()
                ));
            }
            let mut ns_name: Option<String> = None;
            let mut entries = Vec::new();
            let mut it = args.into_iter();
            while let (Some(k), Some(v)) = (it.next(), it.next()) {
                if let (Value::Str(ks), Value::Str(vs)) = (&k, &v) {
                    if ks.as_ref() == "__spid3r_ns__" && ns_name.is_none() {
                        ns_name = Some(vs.to_string());
                        continue;
                    }
                }
                let key = crate::value::as_map_key(&k)?;
                if let Some(slot) = entries
                    .iter_mut()
                    .find(|(ek, _): &&mut (crate::value::MapKey, Value)| *ek == key)
                {
                    slot.1 = v;
                } else {
                    entries.push((key, v));
                }
            }
            Ok(Value::Map(new_ref(seq::MapData::named_namespace(
                ns_name,
                entries,
                FxHashSet::default(),
            ))))
        }
        "set" => {
            if args.len() == 1
                && matches!(
                    &args[0],
                    Value::List(_)
                        | Value::VecDyn(_)
                        | Value::Set(_)
                        | Value::Tuple(_)
                        | Value::Stack(_)
                        | Value::Queue(_)
                        | Value::Deque(_)
                        | Value::LinkedList(_)
                        | Value::SinglyList(_)
                        | Value::DoublyList(_)
                )
            {
                return Err(format!(
                    "set() takes element arguments like set(1, 2, 3), not a single {}; pass individual elements or insert items with s.add(x)",
                    crate::value::type_name(&args[0])
                ));
            }
            let mut s = seq::SetData::default();
            for a in args {
                if s.find(&a).is_none() {
                    s.push_unchecked(a);
                }
            }
            Ok(Value::Set(seq::make_set_ref(s)))
        }
        "tuple" => Ok(Value::tuple(args)),
        "binary_tree" => {
            let mut tree = nodes::BinTreeData::new();
            for a in args {
                tree.insert(a)?;
            }
            Ok(Value::BinTree(new_ref(tree)))
        }
        "bst" => Ok(Value::Bst(new_ref(nodes::BstData::new()))),
        "heap" => {
            let s = want_str(&one(name, &args)?, "heap")?;
            let min = misc::parse_direction(&s)?;
            Ok(Value::Heap(new_ref(misc::HeapData::new(min))))
        }
        "priority_queue" => {
            let min = if args.is_empty() {
                true
            } else {
                misc::parse_direction(&want_str(&args[0], "priority_queue")?)?
            };
            Ok(Value::PrioQueue(new_ref(misc::PrioQueueData::new(min))))
        }
        "graph" => {
            let s = want_str(&one(name, &args)?, "graph")?;
            let directed = match s.as_str() {
                "directed" => true,
                "undirected" => false,
                other => {
                    return Err(format!(
                        "graph expects \"directed\" or \"undirected\", found \"{}\"",
                        other
                    ))
                }
            };
            Ok(Value::Graph(new_ref(misc::GraphData::new(directed))))
        }
        "hash_table" => Ok(Value::HashTable(new_ref(misc::HashTableData::new()))),
        "trie" => Ok(Value::Trie(super::new_acyclic_ref(misc::TrieData::new()))),
        "vector" => {
            if args.is_empty() {
                Ok(Value::Vector(super::new_acyclic_ref(misc::VectorData {
                    data: Vec::new(),
                })))
            } else if args.len() == 1 {
                match &args[0] {
                    Value::List(l) | Value::VecDyn(l) => {
                        let items = l.lock().unwrap().clone_items();
                        if items.len() > misc::MAX_VECTOR_ELEMENTS {
                            return Err(format!(
                                "vector of {} elements is too large (max {})",
                                items.len(),
                                misc::MAX_VECTOR_ELEMENTS
                            ));
                        }
                        let mut data = Vec::with_capacity(items.len());
                        for it in &items {
                            data.push(want_num(it, "vector")?);
                        }
                        Ok(Value::Vector(super::new_acyclic_ref(misc::VectorData {
                            data,
                        })))
                    }
                    Value::Tuple(t) => {
                        let items = t.lock().unwrap().clone();
                        if items.len() > misc::MAX_VECTOR_ELEMENTS {
                            return Err(format!(
                                "vector of {} elements is too large (max {})",
                                items.len(),
                                misc::MAX_VECTOR_ELEMENTS
                            ));
                        }
                        let mut data = Vec::with_capacity(items.len());
                        for it in &items {
                            data.push(want_num(it, "vector")?);
                        }
                        Ok(Value::Vector(super::new_acyclic_ref(misc::VectorData {
                            data,
                        })))
                    }
                    Value::Vector(v) => {
                        let data = v.lock().unwrap().data.clone();
                        Ok(Value::Vector(super::new_acyclic_ref(misc::VectorData {
                            data,
                        })))
                    }
                    Value::Int(n) => {
                        if *n < 0 {
                            return Err("vector length must be non-negative".to_string());
                        }
                        let nu = *n as usize;
                        if nu > misc::MAX_VECTOR_ELEMENTS {
                            return Err(format!(
                                "vector of {} elements is too large (max {})",
                                nu,
                                misc::MAX_VECTOR_ELEMENTS
                            ));
                        }
                        Ok(Value::Vector(super::new_acyclic_ref(misc::VectorData {
                            data: vec![0.0; nu],
                        })))
                    }
                    other => Err(format!(
                        "vector expects an int length or list of numbers, found {}",
                        super::type_name(other)
                    )),
                }
            } else if args.len() == 2 {
                let n = want_int(&args[0], "vector")?;
                if n < 0 {
                    return Err("vector length must be non-negative".to_string());
                }
                let nu = n as usize;
                if nu > misc::MAX_VECTOR_ELEMENTS {
                    return Err(format!(
                        "vector of {} elements is too large (max {})",
                        nu,
                        misc::MAX_VECTOR_ELEMENTS
                    ));
                }
                let fill = want_num(&args[1], "vector")?;
                Ok(Value::Vector(super::new_acyclic_ref(misc::VectorData {
                    data: vec![fill; nu],
                })))
            } else {
                Err(format!(
                    "vector expects at most 2 arguments, got {}",
                    args.len()
                ))
            }
        }
        "bytes" => {
            if args.is_empty() {
                Ok(Value::Bytes(super::new_acyclic_ref(Vec::new())))
            } else if args.len() == 1 {
                match &args[0] {
                    Value::Int(n) => {
                        if *n < 0 {
                            return Err("bytes length must be non-negative".to_string());
                        }
                        let nu = *n as usize;
                        if nu > 16_777_216 {
                            return Err(format!("bytes size {} is too large (max 16777216)", nu));
                        }
                        crate::budget::charge_active_budget_bytes(nu)?;
                        crate::budget::check_single_allocation(nu)?;
                        Ok(Value::Bytes(super::new_acyclic_ref(vec![0u8; nu])))
                    }
                    Value::List(l) | Value::VecDyn(l) => {
                        let items = l.lock().unwrap().clone_items();
                        let mut data = Vec::with_capacity(items.len());
                        for it in items {
                            let b = want_int(&it, "bytes")?;
                            if !(0..=255).contains(&b) {
                                return Err(format!("byte value must be between 0 and 255, got {}", b));
                            }
                            data.push(b as u8);
                        }
                        Ok(Value::Bytes(super::new_acyclic_ref(data)))
                    }
                    Value::Tuple(t) => {
                        let items = t.lock().unwrap().clone();
                        let mut data = Vec::with_capacity(items.len());
                        for it in items {
                            let b = want_int(&it, "bytes")?;
                            if !(0..=255).contains(&b) {
                                return Err(format!("byte value must be between 0 and 255, got {}", b));
                            }
                            data.push(b as u8);
                        }
                        Ok(Value::Bytes(super::new_acyclic_ref(data)))
                    }
                    Value::Str(s) => Ok(Value::Bytes(super::new_acyclic_ref(s.as_bytes().to_vec()))),
                    Value::Bytes(b) => {
                        let data = b.lock().unwrap().clone();
                        Ok(Value::Bytes(super::new_acyclic_ref(data)))
                    }
                    other => Err(format!(
                        "bytes expects an integer size, list of byte ints, string, or bytes; found {}",
                        super::type_name(other)
                    )),
                }
            } else if args.len() == 2 {
                let n = want_int(&args[0], "bytes")?;
                if n < 0 {
                    return Err("bytes length must be non-negative".to_string());
                }
                let nu = n as usize;
                if nu > 16_777_216 {
                    return Err(format!("bytes size {} is too large (max 16777216)", nu));
                }
                let fill = want_int(&args[1], "bytes")?;
                if !(0..=255).contains(&fill) {
                    return Err(format!(
                        "byte value must be between 0 and 255, got {}",
                        fill
                    ));
                }
                crate::budget::charge_active_budget_bytes(nu)?;
                crate::budget::check_single_allocation(nu)?;
                Ok(Value::Bytes(super::new_acyclic_ref(vec![fill as u8; nu])))
            } else {
                Err(format!(
                    "bytes expects at most 2 arguments, got {}",
                    args.len()
                ))
            }
        }
        "matrix_from_list" => {
            want("matrix_from_list", &args, 1)?;
            misc::matrix_from_list_val(&args[0])
        }
        "matrix" => {
            if args.len() == 1 && matches!(&args[0], Value::List(_) | Value::VecDyn(_)) {
                return misc::matrix_from_list_val(&args[0]);
            }
            if args.len() < 2 || args.len() > 3 {
                return Err(format!(
                    "matrix expects rows, cols, [fill]; got {} args",
                    args.len()
                ));
            }
            let rows = want_int(&args[0], "matrix")?;
            let cols = want_int(&args[1], "matrix")?;
            let fill = if args.len() == 3 {
                want_num(&args[2], "matrix")?
            } else {
                0.0
            };
            if rows < 0 || cols < 0 {
                return Err("matrix dimensions must be non-negative".to_string());
            }
            let (ru, cu) = (rows as usize, cols as usize);
            misc::check_matrix_dims(ru, cu)?;
            Ok(Value::Matrix(super::new_acyclic_ref(
                misc::MatrixData::new(ru, cu, fill),
            )))
        }
        "ring_buffer" => {
            let cap = want_int(&one(name, &args)?, "ring_buffer")?;
            if cap < 1 {
                return Err("ring_buffer capacity must be at least 1".to_string());
            }
            // R9-5: align ceiling with `bytes` and `matrix` (16,777,216 elements)
            // so `ring_buffer(i64max)` returns a clean catchable error.
            const MAX_RING_CAP: i64 = 16_777_216;
            if cap > MAX_RING_CAP {
                return Err(format!(
                    "ring_buffer capacity {} is too large (max {})",
                    cap, MAX_RING_CAP
                ));
            }
            Ok(Value::Ring(new_ref(misc::RingData {
                cap: cap as usize,
                items: VecDeque::new(),
            })))
        }
        "bag" => Ok(Value::Bag(new_ref(misc::BagData::default()))),
        "ref" => Ok(Value::RefBox(new_ref(misc::RefBoxData {
            value: one(name, &args)?,
        }))),
        "weak_map" => {
            want(name, &args, 0)?;
            Ok(Value::WeakMap(new_ref(misc::WeakMapData::default())))
        }
        "fixed_array" => {
            if !(1..=2).contains(&args.len()) {
                return Err(format!(
                    "fixed_array expects 1 or 2 arguments (length, default?), got {}",
                    args.len()
                ));
            }
            let n_i = want_int(&args[0], "fixed_array")?;
            if n_i < 0 {
                return Err("fixed_array length must be non-negative".to_string());
            }
            const MAX_FIXED_LEN: i64 = 16_777_216;
            if n_i > MAX_FIXED_LEN {
                return Err(format!(
                    "fixed_array length {} is too large (max {})",
                    n_i, MAX_FIXED_LEN
                ));
            }
            let n = n_i as usize;
            let fill = args.get(1).cloned().unwrap_or(Value::Null);
            let mut items = Vec::new();
            items
                .try_reserve_exact(n)
                .map_err(|_| "out of memory: fixed_array allocation failed".to_string())?;
            items.resize(n, fill);
            Ok(Value::FixedArray(new_ref(misc::FixedArrayData { items })))
        }
        "channel" => {
            // V9: `channel()` or `channel(0)` is unbounded; `channel(n)` with
            // `n >= 1` creates a bounded channel applying backpressure on send.
            const MAX_CHANNEL_CAP: i64 = 16_777_216;
            let cap = match args.as_slice() {
                [] => None,
                [v] => {
                    let n = want_int(v, "channel")?;
                    if n < 0 {
                        return Err("channel capacity must be non-negative".to_string());
                    }
                    if n > MAX_CHANNEL_CAP {
                        return Err(format!(
                            "channel capacity {} is too large (max {})",
                            n, MAX_CHANNEL_CAP
                        ));
                    }
                    if n == 0 {
                        None
                    } else {
                        Some(n as usize)
                    }
                }
                _ => {
                    return Err(format!(
                        "channel expects 0 or 1 argument, got {}",
                        args.len()
                    ));
                }
            };
            Ok(Value::Channel(Arc::new(ChannelData::with_capacity(cap))))
        }
        "mutex" => Ok(Value::MutexVal(Arc::new(MutexData::new(one(name, &args)?)))),
        "rwlock" => {
            let init = match args.as_slice() {
                [] => Value::Null,
                [v] => v.clone(),
                _ => {
                    return Err(format!(
                        "rwlock expects 0 or 1 argument, got {}",
                        args.len()
                    ));
                }
            };
            Ok(Value::RwLockVal(Arc::new(RwLockData::new(init))))
        }
        "atomic_int" => {
            let init = match args.as_slice() {
                [] => 0,
                [Value::Int(n)] => *n,
                [other] => {
                    return Err(format!(
                        "atomic_int expects an int initial value, found {}",
                        crate::value::type_name(other)
                    ))
                }
                _ => {
                    return Err(format!(
                        "atomic_int expects 0 or 1 argument, got {}",
                        args.len()
                    ))
                }
            };
            Ok(Value::AtomicInt(Arc::new(
                std::sync::atomic::AtomicI64::new(init),
            )))
        }
        "some" => Ok(Value::some(one(name, &args)?)),
        "none" => {
            if !args.is_empty() {
                return Err("none takes no arguments".to_string());
            }
            Ok(Value::Option(None))
        }
        "ok" => Ok(Value::ok(one(name, &args)?)),
        "err" => Ok(Value::err(one(name, &args)?)),
        _ => Err(format!("unknown constructor '{}'", name)),
    }
}

fn one(name: &str, args: &[Value]) -> Result<Value, String> {
    if args.len() == 1 {
        Ok(args[0].clone())
    } else {
        Err(format!("{} expects 1 argument, got {}", name, args.len()))
    }
}

// -------------------------------------------------------------- method call

/// Who can call a Spid3r function back (for higher-order methods such as
/// `list.map(f)`). Each engine implements this: the tree interpreter calls
/// `Function` values directly, the bytecode VM pushes a frame and runs to its
/// own depth. The native AOT backend and other contexts without a caller use
/// `NoCallbacks`.
pub trait CallbackHost {
    fn call_callback(&mut self, f: &Value, args: Vec<Value>) -> Result<Value, String>;
}

/// Fallback host: rejects callbacks with a clear message instead of silently
/// misbehaving.
pub struct NoCallbacks;

impl CallbackHost for NoCallbacks {
    fn call_callback(&mut self, _f: &Value, _args: Vec<Value>) -> Result<Value, String> {
        Err(
            "higher-order methods with callbacks are not supported in this context \
             (they require the tree interpreter or the bytecode VM)"
                .to_string(),
        )
    }
}

/// The list methods dispatched through [`list_callback_method`]: the ones that
/// take a Spid3r function as an argument (`map`, `filter`, ...), the sort
/// variants that need the same snapshot-before-callback discipline, and
/// `argsort`, which shares the index machinery. Every one of them operates on
/// the snapshot the caller takes — never on the live list.
pub fn is_callback_method(name: &str) -> bool {
    matches!(
        name,
        "map"
            | "filter"
            | "reduce"
            | "for_each"
            | "all"
            | "any"
            | "sort_by"
            | "sorted_by"
            | "sort_by_key"
            | "sorted_by_key"
            | "argsort"
            | "with_read"
            | "with_write"
            // option/result combinators: the VM has to route these through a
            // callback host as well, or they fail with "higher-order methods …
            // not supported in this context".
            | "and_then"
            | "map_err"
            | "unwrap_or_else"
    )
}

/// How many times a detached mutator retries when the container changed
/// between its snapshot and the commit (bounded so a hot loop of concurrent
/// mutations fails cleanly instead of spinning; 32 consecutive losses on a
/// small container is effectively unreachable for real programs).
const SNAPSHOT_RETRIES: usize = 32;

/// Run a snapshot-then-commit operation with bounded retries. `attempt` must
/// take a *fresh* snapshot each time; it returns [`seq::CONFLICT`] when the
/// container changed underneath it (audit A-7: mutators stay linearizable
/// without holding the receiver's lock across a value comparison).
fn with_snapshot_retry<T>(mut attempt: impl FnMut() -> Result<T, String>) -> Result<T, String> {
    for _ in 0..SNAPSHOT_RETRIES {
        match attempt() {
            Err(e) if e == seq::CONFLICT => {
                std::thread::yield_now();
                continue;
            }
            other => return other,
        }
    }
    Err("the container is being mutated concurrently; retry".to_string())
}

pub fn call_method(obj: &Value, name: &str, args: Vec<Value>) -> Result<Value, String> {
    call_method_host(&mut NoCallbacks, obj, name, args)
}

pub fn call_method_host(
    host: &mut dyn CallbackHost,
    obj: &Value,
    name: &str,
    args: Vec<Value>,
) -> Result<Value, String> {
    // A thrown value stashed by an earlier operation on this thread whose
    // String error was handled outside an engine seam must never attach itself
    // to this call's error (audit A-9 hygiene).
    crate::sched::clear_error_thrown();
    // clone() is universal: deep copy for collections, identity for functions.
    if name == "clone" {
        return Ok(deep_clone(obj));
    }
    // A **module namespace** is a map whose entries are the module's exports.
    // An exported function wins over the map's own method of the same name:
    // `mu.get()` must call the module's `get`, not `map.get` (which would
    // demand a key argument and fail).
    if let Value::Map(d) = obj {
        if name == "__spid3r_seal_enum" || name == "__spid3r_is_enum" {
            return d.lock().unwrap().method(name, &args);
        }
        let exported = {
            let guard = d.lock().unwrap();
            if !guard.namespace {
                None
            } else {
                let key = super::MapKey::Str(name.to_string().into());
                guard.find(&key).map(|i| {
                    (
                        guard.get_value_at(i).unwrap().clone(),
                        guard.is_frozen(&key),
                    )
                })
            }
        };
        if let Some((v, frozen)) = exported {
            if frozen {
                return Err(format!(
                    "cannot call constant '{}' (it is a public const of the module)",
                    name
                ));
            }
            if matches!(
                v,
                Value::Function(_)
                    | Value::VFunc(_)
                    | Value::Native(_)
                    | Value::NativeClosure(_)
                    | Value::Cfn(_)
                    | Value::CClass(_)
            ) {
                // The lock is released before the call: the callee may touch
                // the namespace again.
                return host.call_callback(&v, args);
            }
        }
    }
    match obj {
        Value::List(d) | Value::VecDyn(d) => {
            if name == "view" {
                return list_view_from_args(obj, &args);
            }
            if is_callback_method(name) {
                // Snapshot the items so the callback cannot mutate the list
                // while it is being iterated (both engines share this rule).
                let items = d.lock().unwrap().clone_items();
                // `obj` is passed through for the in-place variants; it is
                // never locked until every callback has returned.
                return list_callback_method(host, Some(obj), &items, name, &args);
            }
            if name == "append" && args.len() == 1 {
                if let Value::List(o) | Value::VecDyn(o) = &args[0] {
                    if std::sync::Arc::ptr_eq(d, o) {
                        let cur_len = d.lock().unwrap().len();
                        crate::budget::check_vec_grow::<Value>(cur_len, cur_len)?;
                        let extra = d.lock().unwrap().clone_items();
                        let need_track = {
                            let mut g = d.lock().unwrap();
                            g.try_reserve_items(extra.len())?;
                            let nt = !g.gc_tracked;
                            if nt {
                                g.gc_tracked = true;
                            }
                            g.extend_items(extra);
                            nt
                        };
                        if need_track {
                            crate::value::gc::track(d.clone());
                        }
                        return Ok(Value::Null);
                    }
                }
            }
            if matches!(name, "vec_add" | "vec_sub" | "vec_mul" | "vec_div" | "dot") {
                return seq::vec_numeric_binary(d, name, &args);
            }
            if matches!(
                name,
                "contains"
                    | "index_of"
                    | "remove"
                    | "slice"
                    | "join"
                    | "unique"
                    | "isin"
                    | "factorize"
            ) {
                // Audit A-7: these compare or deep-clone item values, and an
                // item can be (or reach) the receiver — running them under
                // the receiver's Mutex would re-lock it and hang. Snapshot
                // with the lock released, then operate on the snapshot;
                // `remove` retries if the list moved underneath it.
                // F-6 added `join` for the same reason: auto-stringify calls
                // `display_value`, which locks any container it stringifies.
                return with_snapshot_retry(|| {
                    let items = d.lock().unwrap().clone_items();
                    seq::vec_detached(d, &items, name, &args)
                });
            }
            let track_args = matches!(name, "push" | "set" | "insert" | "append");
            if track_args {
                for a in &args {
                    seq::track_if_untracked(a);
                }
            }
            let has_non_scalar =
                track_args && args.iter().any(|a| !seq::is_non_recursive_scalar(a));
            let mut need_track_self = false;
            let res = {
                let mut g = d.lock().unwrap();
                let r = g.method(name, &args);
                if r.is_ok()
                    && !g.gc_tracked
                    && (has_non_scalar
                        || (track_args && g.len() >= 256 && crate::budget::active_mem_cap_mb() > 0))
                {
                    g.gc_tracked = true;
                    need_track_self = true;
                }
                r
            };
            if need_track_self {
                crate::value::gc::track(d.clone());
            }
            res
        }
        Value::Stack(d) => {
            if matches!(name, "contains" | "to_list") {
                let items = d.lock().unwrap().items.clone();
                return seq::seq_detached(&items, name, &args);
            }
            d.lock().unwrap().method(name, &args)
        }
        Value::Queue(d) => {
            if matches!(name, "contains" | "to_list") {
                let items: Vec<Value> = d.lock().unwrap().items.iter().cloned().collect();
                return seq::seq_detached(&items, name, &args);
            }
            d.lock().unwrap().method(name, &args)
        }
        Value::Deque(d) => {
            if matches!(name, "contains" | "to_list") {
                let items: Vec<Value> = d.lock().unwrap().items.iter().cloned().collect();
                return seq::seq_detached(&items, name, &args);
            }
            d.lock().unwrap().method(name, &args)
        }
        Value::LinkedList(d) | Value::SinglyList(d) | Value::DoublyList(d) => {
            if name == "to_list" && args.is_empty() {
                // Snapshot the node values under the list's lock, then
                // deep-clone outside it: a node value can be the list itself,
                // and deep_clone would re-lock the mutex dispatch already
                // holds (audit F3/p06).
                let vals = d.lock().unwrap().to_vec();
                return Ok(make_list(vals.iter().map(deep_clone).collect()));
            }
            d.lock().unwrap().method(name, &args)
        }
        Value::Map(d) => {
            if name == "values" && args.is_empty() {
                // Snapshot the entries under the map's lock, then deep-clone
                // the values outside it: a value can be the map itself, and
                // deep_clone would re-lock the mutex dispatch already holds
                // (audit F3/p05).
                let values = d.lock().unwrap().clone_values();
                return Ok(seq::map_values_slice_out(&values));
            }
            if name == "items" && args.is_empty() {
                // Snapshot entries under the map's lock before building tuples
                // so `Value::tuple` / `track_if_untracked` never re-locks `d`.
                let entries = d.lock().unwrap().clone_entries();
                return Ok(seq::make_list(
                    entries
                        .iter()
                        .map(|(k, v)| Value::tuple(vec![key_to_value(k), v.clone()]))
                        .collect(),
                ));
            }
            if seq::is_builtin_map_method(name) {
                let val_non_scalar =
                    name == "set" && args.len() == 2 && !seq::is_non_recursive_scalar(&args[1]);
                if val_non_scalar {
                    seq::track_if_untracked(&args[1]);
                }
                let mut need_track_self = false;
                let res = {
                    let mut g = d.lock().unwrap();
                    let r = g.method(name, &args);
                    if r.is_ok()
                        && !g.gc_tracked
                        && (val_non_scalar
                            || (name == "set"
                                && g.len() >= 256
                                && crate::budget::active_mem_cap_mb() > 0))
                    {
                        g.gc_tracked = true;
                        need_track_self = true;
                    }
                    r
                };
                if need_track_self {
                    crate::value::gc::track(d.clone());
                }
                res
            } else {
                let key = crate::value::MapKey::Str(name.into());
                let (callable, is_ns, ns_name) = {
                    let guard = d.lock().unwrap();
                    (
                        guard
                            .find(&key)
                            .and_then(|i| guard.get_value_at(i))
                            .cloned(),
                        guard.namespace,
                        guard.namespace_name().map(str::to_string),
                    )
                };
                match callable {
                    Some(f) => {
                        if crate::value::is_callable(&f) {
                            host.call_callback(&f, args)
                        } else {
                            Err(format!(
                                "'{}' is not callable (found {})",
                                name,
                                super::type_name(&f)
                            ))
                        }
                    }
                    None if is_ns => match ns_name {
                        Some(m) => Err(format!("module '{}' has no public function '{}'", m, name)),
                        None => Err(format!("module has no public function '{}'", name)),
                    },
                    None => Err(format!("map has no method or function '{}'", name)),
                }
            }
        }
        Value::Set(d) => {
            if matches!(
                name,
                "union" | "intersection" | "intersect" | "difference" | "is_subset" | "is_superset"
            ) && args.len() == 1
            {
                if let Value::Set(o) = &args[0] {
                    // Snapshot both sides under their own locks and release
                    // before any values_equal/deep_clone recursion: items can
                    // be (or reach) either set, and the comparison re-locks
                    // both containers — the old ptr_eq self-guard plus the
                    // as_set guard deadlocked on mutually self-referencing
                    // sets (audit F3/p03).
                    let self_items = d.lock().unwrap().items.clone();
                    let other_items = o.lock().unwrap().items.clone();
                    return seq::set_op(name, self_items, other_items);
                }
            }
            if matches!(name, "push" | "add" | "remove" | "contains")
                && args.len() == 1
                && crate::value::is_scalar(&args[0])
            {
                // Scalar operands never lock any nested container, so we can
                // query/mutate the side-index directly without cloning `items`.
                let mut need_track = false;
                let res = {
                    let mut g = d.lock().unwrap();
                    let r = g.method(name, &args);
                    if r.is_ok()
                        && matches!(name, "push" | "add")
                        && !g.gc_tracked
                        && g.items.len() >= 256
                        && crate::budget::active_mem_cap_mb() > 0
                    {
                        g.gc_tracked = true;
                        need_track = true;
                    }
                    r
                };
                if need_track {
                    crate::value::gc::track(d.clone());
                }
                return res;
            }
            if matches!(name, "push" | "add" | "remove" | "contains" | "to_list") {
                // Audit A-7: snapshot-then-operate, see the list arm above.
                // `add`/`remove` verify the snapshot before committing and
                // retry, so concurrent adds cannot duplicate an element.
                return with_snapshot_retry(|| {
                    let items = d.lock().unwrap().items.clone();
                    seq::set_detached(d, items, name, &args)
                });
            }
            d.lock().unwrap().method(name, &args)
        }
        Value::BinTree(d) => {
            if matches!(name, "inorder" | "preorder" | "postorder" | "level_order") {
                // Audit A-7: traversals deep-clone node values, which can be
                // the tree itself; deep-clone with the container lock off.
                return nodes::bintree_traverse_detached(d, name);
            }
            d.lock().unwrap().method(name, &args)
        }
        Value::Bst(d) => d.lock().unwrap().method(name, &args),
        Value::Heap(d) => {
            if name == "merge" && args.len() == 1 {
                if let Value::Heap(o) = &args[0] {
                    if std::sync::Arc::ptr_eq(d, o) {
                        return Err("cannot merge a heap with itself".to_string());
                    }
                }
            }
            d.lock().unwrap().method(name, &args)
        }
        Value::PrioQueue(d) => d.lock().unwrap().method(name, &args),
        Value::Graph(d) => {
            if matches!(
                name,
                "has_node"
                    | "neighbors"
                    | "path_exists"
                    | "find_path"
                    | "dijkstra"
                    | "bfs"
                    | "dfs"
                    | "nodes"
                    | "n_nodes"
                    | "n_edges"
                    | "is_connected"
                    | "cycle"
                    | "has_cycle"
                    | "add_node"
                    | "remove_node"
                    | "add_edge"
                    | "remove_edge"
                    | "replace"
            ) {
                // Audit A-7: node resolution is values_equal over node values,
                // which can be (or reach) the graph itself.
                return misc::graph_detached(d, name, &args);
            }
            d.lock().unwrap().method(name, &args)
        }
        Value::HashTable(d) => d.lock().unwrap().method(name, &args),
        Value::Trie(d) => d.lock().unwrap().method(name, &args),
        Value::Matrix(d) => {
            if matches!(
                name,
                "add" | "mul" | "matmul" | "sub" | "hadamard" | "solve"
            ) && args.len() == 1
            {
                if let Value::Matrix(o) = &args[0] {
                    if std::sync::Arc::ptr_eq(d, o) {
                        let snap = {
                            let m = d.lock().unwrap();
                            MatrixData {
                                rows: m.rows,
                                cols: m.cols,
                                data: m.data.clone(),
                            }
                        };
                        return d
                            .lock()
                            .unwrap()
                            .method(name, &[Value::Matrix(super::new_acyclic_ref(snap))]);
                    }
                }
            }
            d.lock().unwrap().method(name, &args)
        }
        Value::Vector(d) => {
            if matches!(name, "add" | "sub" | "mul" | "div" | "dot") && args.len() == 1 {
                if let Value::Vector(o) = &args[0] {
                    if std::sync::Arc::ptr_eq(d, o) {
                        let snap = {
                            let v = d.lock().unwrap();
                            misc::VectorData {
                                data: v.data.clone(),
                            }
                        };
                        return d
                            .lock()
                            .unwrap()
                            .method(name, &[Value::Vector(super::new_acyclic_ref(snap))]);
                    }
                }
            }
            d.lock().unwrap().method(name, &args)
        }
        Value::Bytes(d) => misc::bytes_method(d, name, &args),
        Value::ListView(v) => list_view_method(v, name, &args),
        Value::Ring(d) => {
            if name == "contains" {
                // Audit A-7: snapshot-then-operate, see the list arm above.
                let items: Vec<Value> = d.lock().unwrap().items.iter().cloned().collect();
                return seq::seq_detached(&items, name, &args);
            }
            d.lock().unwrap().method(name, &args)
        }
        Value::WeakMap(d) => d.lock().unwrap().method(name, &args),
        Value::FixedArray(d) => {
            if name == "contains" || name == "index_of" {
                let items = d.lock().unwrap().items.clone();
                if name == "contains" {
                    return seq::seq_detached(&items, name, &args);
                }
                want(name, &args, 1)?;
                let idx = items
                    .iter()
                    .position(|v| values_equal(v, &args[0]))
                    .map(|i| i as i64)
                    .unwrap_or(-1);
                return Ok(Value::Int(idx));
            }
            d.lock().unwrap().method(name, &args)
        }
        Value::Bag(d) => {
            if matches!(name, "push" | "add" | "remove" | "count_of" | "contains")
                && args.len() == 1
                && crate::value::is_scalar(&args[0])
            {
                // Scalar operands never lock any nested container, so we can
                // query/mutate `counts` directly without cloning or CAS retries.
                return d.lock().unwrap().method(name, &args);
            }
            if matches!(name, "push" | "add" | "remove" | "count_of" | "contains") {
                // Audit A-7: snapshot-then-operate, see the list arm above;
                // `add` verifies the snapshot before committing so two tasks
                // adding an equal value cannot create two entries for it.
                return with_snapshot_retry(|| {
                    let counts = d.lock().unwrap().counts.clone();
                    misc::bag_detached(d, counts, name, &args)
                });
            }
            d.lock().unwrap().method(name, &args)
        }
        Value::RefBox(d) => d.lock().unwrap().method(name, &args),
        Value::Str(s) => string_method_thin(s, name, &args),
        Value::Tuple(t) => misc::tuple_method(&t.lock().unwrap(), name, &args),
        Value::Option(o) => option_method(host, o.as_ref().map(|b| &b.0), name, &args),
        Value::Result(r) => {
            let rr: Result<&Value, &Value> = match &r.0 {
                Ok(v) => Ok(v),
                Err(e) => Err(e),
            };
            result_method(host, rr, name, &args)
        }
        Value::Task(t) => task_method(t, name, &args),
        Value::Channel(c) => channel_method(c, name, args),
        Value::MutexVal(m) => mutex_method(host, m, name, &args),
        Value::RwLockVal(rw) => rwlock_method(host, rw, name, &args),
        Value::AtomicInt(a) => atomic_int_method(a, name, &args),
        Value::Database(d) => match DATABASE_METHOD_HOOK.get() {
            Some(f) => f(d, name, &args),
            None => Err("database support not registered".to_string()),
        },
        Value::IoBuf(d) => {
            if name == "copy_from" {
                return misc::copy_into_iobuf(d, 0, None, true, "iobuf.copy_from", &args);
            }
            if name == "memcmp" {
                const WHO: &str = "iobuf.memcmp";
                want(WHO, &args, 4)?;
                let len_i = want_int(&args[3], WHO)?;
                if len_i < 0 {
                    return Err(format!("{}: negative length {}", WHO, len_i));
                }
                crate::budget::charge_active_budget_bytes(len_i as usize)?;
                let recv = Value::IoBuf(d.clone());
                return misc::with_two_byte_slices(
                    &recv,
                    Some(&args[0]),
                    Some(&args[3]),
                    &args[1],
                    Some(&args[2]),
                    Some(&args[3]),
                    WHO,
                    |a, b| Ok(Value::Int(misc::slice_cmp_i64(a, b))),
                );
            }
            let mut g = d.inner.lock().unwrap();
            match name {
                "len" => {
                    want(name, &args, 0)?;
                    Ok(Value::Int(g.len as i64))
                }
                "cap" | "capacity" => {
                    want(name, &args, 0)?;
                    Ok(Value::Int(g.slab.capacity() as i64))
                }
                "cursor" => {
                    want(name, &args, 0)?;
                    Ok(Value::Int(g.cursor as i64))
                }
                "get" => {
                    want(name, &args, 1)?;
                    let idx = want_index(&args[0], "iobuf.get index")?;
                    if idx >= g.len {
                        return Err(format!("iobuf index {} out of bounds (len={})", idx, g.len));
                    }
                    Ok(Value::Int(g.slab.as_slice()[idx] as i64))
                }
                "set" => {
                    want(name, &args, 2)?;
                    let idx = want_index(&args[0], "iobuf.set index")?;
                    let b = want_int(&args[1], "iobuf.set byte")?;
                    if !(0..=255).contains(&b) {
                        return Err(format!("byte value must be 0..=255, got {}", b));
                    }
                    let cap = g.slab.capacity();
                    if idx >= cap {
                        return Err(format!("iobuf index {} out of capacity {}", idx, cap));
                    }
                    g.slab.as_mut_slice()[idx] = b as u8;
                    if idx + 1 > g.len {
                        g.len = idx + 1;
                    }
                    Ok(Value::Null)
                }
                "read_u16_be" | "read_u16_le" => {
                    want(name, &args, 1)?;
                    let s = misc::check_slab_span(&args[0], 2, g.len, &format!("iobuf.{}", name))?;
                    let sl = &g.slab.as_slice()[s..s + 2];
                    let raw = [sl[0], sl[1]];
                    let val = if name.ends_with("_be") {
                        u16::from_be_bytes(raw)
                    } else {
                        u16::from_le_bytes(raw)
                    };
                    Ok(Value::Int(val as i64))
                }
                "read_u32_be" | "read_u32_le" => {
                    want(name, &args, 1)?;
                    let s = misc::check_slab_span(&args[0], 4, g.len, &format!("iobuf.{}", name))?;
                    let sl = &g.slab.as_slice()[s..s + 4];
                    let raw = [sl[0], sl[1], sl[2], sl[3]];
                    let val = if name.ends_with("_be") {
                        u32::from_be_bytes(raw)
                    } else {
                        u32::from_le_bytes(raw)
                    };
                    Ok(Value::Int(val as i64))
                }
                "read_i32_be" | "read_i32_le" => {
                    want(name, &args, 1)?;
                    let s = misc::check_slab_span(&args[0], 4, g.len, &format!("iobuf.{}", name))?;
                    let sl = &g.slab.as_slice()[s..s + 4];
                    let raw = [sl[0], sl[1], sl[2], sl[3]];
                    let val = if name.ends_with("_be") {
                        i32::from_be_bytes(raw)
                    } else {
                        i32::from_le_bytes(raw)
                    };
                    Ok(Value::Int(val as i64))
                }
                "read_i64_be" | "read_i64_le" => {
                    want(name, &args, 1)?;
                    let s = misc::check_slab_span(&args[0], 8, g.len, &format!("iobuf.{}", name))?;
                    let sl = &g.slab.as_slice()[s..s + 8];
                    let raw = [sl[0], sl[1], sl[2], sl[3], sl[4], sl[5], sl[6], sl[7]];
                    let val = if name.ends_with("_be") {
                        i64::from_be_bytes(raw)
                    } else {
                        i64::from_le_bytes(raw)
                    };
                    Ok(Value::Int(val))
                }
                "read_u64_be" | "read_u64_le" => {
                    want(name, &args, 1)?;
                    let s = misc::check_slab_span(&args[0], 8, g.len, &format!("iobuf.{}", name))?;
                    let sl = &g.slab.as_slice()[s..s + 8];
                    let raw = [sl[0], sl[1], sl[2], sl[3], sl[4], sl[5], sl[6], sl[7]];
                    let val = if name.ends_with("_be") {
                        u64::from_be_bytes(raw)
                    } else {
                        u64::from_le_bytes(raw)
                    };
                    Ok(Value::Int(val as i64))
                }
                "read_f64_be" | "read_f64_le" => {
                    want(name, &args, 1)?;
                    let s = misc::check_slab_span(&args[0], 8, g.len, &format!("iobuf.{}", name))?;
                    let sl = &g.slab.as_slice()[s..s + 8];
                    let raw = [sl[0], sl[1], sl[2], sl[3], sl[4], sl[5], sl[6], sl[7]];
                    let val = if name.ends_with("_be") {
                        f64::from_be_bytes(raw)
                    } else {
                        f64::from_le_bytes(raw)
                    };
                    Ok(Value::Float(val))
                }
                "write_u16_be" | "write_u16_le" | "write_u32_be" | "write_u32_le"
                | "write_i32_be" | "write_i32_le" | "write_i64_be" | "write_i64_le"
                | "write_u64_be" | "write_u64_le" | "write_f64_be" | "write_f64_le" => {
                    let who = format!("iobuf.{}", name);
                    if args.len() != 1 && args.len() != 2 {
                        return Err(format!(
                            "{} expects 1 or 2 arguments, got {}",
                            who,
                            args.len()
                        ));
                    }
                    let be = name.ends_with("_be");
                    let width: usize = if name.contains("16") {
                        2
                    } else if name.contains("32") {
                        4
                    } else {
                        8
                    };
                    let cap = g.slab.capacity();
                    let pos = if args.len() == 1 {
                        if g.len.checked_add(width).is_none_or(|e| e > cap) {
                            return Err(format!(
                                "{}: overflow ({} + {} > cap {})",
                                who, g.len, width, cap
                            ));
                        }
                        g.len
                    } else {
                        misc::check_slab_span(&args[0], width, cap, &who)?
                    };
                    let val_arg = if args.len() == 1 { &args[0] } else { &args[1] };
                    let dst = &mut g.slab.as_mut_slice()[pos..pos + width];
                    if name.starts_with("write_u16_") {
                        let v = want_int(val_arg, &who)?;
                        if !(0..=65535).contains(&v) {
                            return Err(format!(
                                "{}: value {} out of u16 range (0..=65535)",
                                who, v
                            ));
                        }
                        let b = if be {
                            (v as u16).to_be_bytes()
                        } else {
                            (v as u16).to_le_bytes()
                        };
                        dst.copy_from_slice(&b);
                    } else if name.starts_with("write_u32_") {
                        let v = want_int(val_arg, &who)?;
                        if !(0..=4_294_967_295).contains(&v) {
                            return Err(format!(
                                "{}: value {} out of u32 range (0..=4294967295)",
                                who, v
                            ));
                        }
                        let b = if be {
                            (v as u32).to_be_bytes()
                        } else {
                            (v as u32).to_le_bytes()
                        };
                        dst.copy_from_slice(&b);
                    } else if name.starts_with("write_i32_") {
                        let v = want_int(val_arg, &who)?;
                        if !(i32::MIN as i64..=i32::MAX as i64).contains(&v) {
                            return Err(format!(
                                "{}: value {} out of i32 range ({}..={})",
                                who,
                                v,
                                i32::MIN,
                                i32::MAX
                            ));
                        }
                        let b = if be {
                            (v as i32).to_be_bytes()
                        } else {
                            (v as i32).to_le_bytes()
                        };
                        dst.copy_from_slice(&b);
                    } else if name.starts_with("write_i64_") {
                        let v = want_int(val_arg, &who)?;
                        let b = if be { v.to_be_bytes() } else { v.to_le_bytes() };
                        dst.copy_from_slice(&b);
                    } else if name.starts_with("write_u64_") {
                        let v = want_int(val_arg, &who)?;
                        let b = if be {
                            (v as u64).to_be_bytes()
                        } else {
                            (v as u64).to_le_bytes()
                        };
                        dst.copy_from_slice(&b);
                    } else {
                        let v = misc::parse_f64_arg(val_arg, &who)?;
                        let b = if be { v.to_be_bytes() } else { v.to_le_bytes() };
                        dst.copy_from_slice(&b);
                    }
                    if pos + width > g.len {
                        g.len = pos + width;
                    }
                    Ok(Value::Null)
                }
                "fill" => {
                    let who = "iobuf.fill";
                    if args.is_empty() || args.len() > 3 {
                        return Err(format!(
                            "{} expects 1 to 3 arguments, got {}",
                            who,
                            args.len()
                        ));
                    }
                    let byte = misc::parse_iobuf_fill_byte(&args[0], who)?;
                    let limit = if args.len() == 3 {
                        g.slab.capacity()
                    } else {
                        g.len
                    };
                    let (off, len) = misc::resolve_fill_span(limit, &args, who)?;
                    crate::budget::charge_active_budget_bytes(len)?;
                    g.slab.as_mut_slice()[off..off + len].fill(byte);
                    if off + len > g.len {
                        g.len = off + len;
                    }
                    Ok(Value::Null)
                }
                "zeroize" => {
                    want(name, &args, 0)?;
                    g.slab.as_mut_slice().fill(0);
                    g.len = 0;
                    g.cursor = 0;
                    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
                    Ok(Value::Null)
                }
                "write_str" | "append_str" => {
                    want(name, &args, 1)?;
                    let s = match &args[0] {
                        Value::Str(s) => s,
                        other => {
                            return Err(format!(
                                "iobuf.{}: expected string, got {}",
                                name,
                                type_name(other)
                            ))
                        }
                    };
                    let bytes = s.as_bytes();
                    let cap = g.slab.capacity();
                    let pos = if name == "write_str" { 0 } else { g.len };
                    if pos + bytes.len() > cap {
                        return Err(format!(
                            "iobuf overflow: {} + {} > cap {}",
                            pos,
                            bytes.len(),
                            cap
                        ));
                    }
                    g.slab.as_mut_slice()[pos..pos + bytes.len()].copy_from_slice(bytes);
                    g.len = pos + bytes.len();
                    Ok(Value::Int(bytes.len() as i64))
                }
                "read_str" | "to_str" => {
                    want(name, &args, 0)?;
                    let len = g.len;
                    let s = String::from_utf8_lossy(&g.slab.as_slice()[..len]).into_owned();
                    Ok(Value::Str(s.into()))
                }
                "to_bytes" => {
                    want(name, &args, 0)?;
                    let len = g.len;
                    Ok(Value::Bytes(super::new_acyclic_ref(
                        g.slab.as_slice()[..len].to_vec(),
                    )))
                }
                "slice" => {
                    if args.is_empty() || args.len() > 2 {
                        return Err(
                            "iobuf.slice(start[, len]) expects 1 or 2 arguments".to_string()
                        );
                    }
                    let start = want_index(&args[0], "iobuf.slice start")?;
                    let slice_len = if args.len() == 2 {
                        want_index(&args[1], "iobuf.slice len")?
                    } else {
                        g.len.saturating_sub(start)
                    };
                    let cap = g.slab.capacity();
                    if start.saturating_add(slice_len) > cap {
                        return Err("iobuf.slice out of bounds".to_string());
                    }
                    Ok(Value::ArenaSlice(Arc::new(super::ArenaSliceData {
                        buf: d.clone(),
                        offset: start,
                        len: slice_len,
                    })))
                }
                "alloc" => {
                    want(name, &args, 1)?;
                    let n = want_index(&args[0], "iobuf.alloc size")?;
                    let cap = g.slab.capacity();
                    if g.cursor.saturating_add(n) > cap {
                        return Err(format!(
                            "iobuf arena exhausted: need {}, rem {}",
                            n,
                            cap.saturating_sub(g.cursor)
                        ));
                    }
                    let off = g.cursor;
                    g.cursor += n;
                    if g.cursor > g.len {
                        g.len = g.cursor;
                    }
                    Ok(Value::ArenaSlice(Arc::new(super::ArenaSliceData {
                        buf: d.clone(),
                        offset: off,
                        len: n,
                    })))
                }
                "reset" => {
                    want(name, &args, 0)?;
                    g.len = 0;
                    g.cursor = 0;
                    g.slab.madvise_free(false);
                    Ok(Value::Null)
                }
                "release" => {
                    want(name, &args, 0)?;
                    g.len = 0;
                    g.cursor = 0;
                    g.slab.madvise_free(true);
                    Ok(Value::Null)
                }
                _ => Err(format!("iobuf has no method '{}'", name)),
            }
        }
        Value::ArenaSlice(d) => match name {
            "len" => {
                want(name, &args, 0)?;
                Ok(Value::Int(d.len as i64))
            }
            "offset" => {
                want(name, &args, 0)?;
                Ok(Value::Int(d.offset as i64))
            }
            "get" => {
                want(name, &args, 1)?;
                let idx = want_index(&args[0], "arena_slice.get index")?;
                if idx >= d.len {
                    return Err(format!(
                        "arena_slice index {} out of bounds (len={})",
                        idx, d.len
                    ));
                }
                let g = d.buf.inner.lock().unwrap();
                Ok(Value::Int(g.slab.as_slice()[d.offset + idx] as i64))
            }
            "set" => {
                want(name, &args, 2)?;
                let idx = want_index(&args[0], "arena_slice.set index")?;
                let b = want_int(&args[1], "arena_slice.set byte")?;
                if !(0..=255).contains(&b) {
                    return Err(format!("byte value must be 0..=255, got {}", b));
                }
                if idx >= d.len {
                    return Err(format!(
                        "arena_slice index {} out of bounds (len={})",
                        idx, d.len
                    ));
                }
                let mut g = d.buf.inner.lock().unwrap();
                g.slab.as_mut_slice()[d.offset + idx] = b as u8;
                Ok(Value::Null)
            }
            "write_str" => {
                want(name, &args, 1)?;
                let s = match &args[0] {
                    Value::Str(s) => s,
                    other => {
                        return Err(format!(
                            "arena_slice.write_str: expected string, got {}",
                            type_name(other)
                        ))
                    }
                };
                let bytes = s.as_bytes();
                if bytes.len() > d.len {
                    return Err(format!(
                        "arena_slice overflow: {} > len {}",
                        bytes.len(),
                        d.len
                    ));
                }
                let mut g = d.buf.inner.lock().unwrap();
                g.slab.as_mut_slice()[d.offset..d.offset + bytes.len()].copy_from_slice(bytes);
                Ok(Value::Int(bytes.len() as i64))
            }
            "read_str" | "to_str" => {
                want(name, &args, 0)?;
                let g = d.buf.inner.lock().unwrap();
                let s = String::from_utf8_lossy(&g.slab.as_slice()[d.offset..d.offset + d.len])
                    .into_owned();
                Ok(Value::Str(s.into()))
            }
            "to_bytes" => {
                want(name, &args, 0)?;
                let g = d.buf.inner.lock().unwrap();
                Ok(Value::Bytes(super::new_acyclic_ref(
                    g.slab.as_slice()[d.offset..d.offset + d.len].to_vec(),
                )))
            }
            "copy_from" => misc::copy_into_iobuf(
                &d.buf,
                d.offset,
                Some(d.len),
                false,
                "arena_slice.copy_from",
                &args,
            ),
            "memcmp" => {
                const WHO: &str = "arena_slice.memcmp";
                want(WHO, &args, 4)?;
                let len_i = want_int(&args[3], WHO)?;
                if len_i < 0 {
                    return Err(format!("{}: negative length {}", WHO, len_i));
                }
                crate::budget::charge_active_budget_bytes(len_i as usize)?;
                let recv = Value::ArenaSlice(d.clone());
                misc::with_two_byte_slices(
                    &recv,
                    Some(&args[0]),
                    Some(&args[3]),
                    &args[1],
                    Some(&args[2]),
                    Some(&args[3]),
                    WHO,
                    |a, b| Ok(Value::Int(misc::slice_cmp_i64(a, b))),
                )
            }
            "fill" => {
                let who = "arena_slice.fill";
                if args.is_empty() || args.len() > 3 {
                    return Err(format!(
                        "{} expects 1 to 3 arguments, got {}",
                        who,
                        args.len()
                    ));
                }
                let byte = misc::parse_iobuf_fill_byte(&args[0], who)?;
                let (off, len) = misc::resolve_fill_span(d.len, &args, who)?;
                crate::budget::charge_active_budget_bytes(len)?;
                let mut g = d.buf.inner.lock().unwrap();
                let start = d.offset + off;
                g.slab.as_mut_slice()[start..start + len].fill(byte);
                Ok(Value::Null)
            }
            "zeroize" => {
                want(name, &args, 0)?;
                let mut g = d.buf.inner.lock().unwrap();
                g.slab.as_mut_slice()[d.offset..d.offset + d.len].fill(0);
                std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
                Ok(Value::Null)
            }
            "read_u16_be" | "read_u16_le" => {
                want(name, &args, 1)?;
                let s =
                    misc::check_slab_span(&args[0], 2, d.len, &format!("arena_slice.{}", name))?;
                let g = d.buf.inner.lock().unwrap();
                let sl = &g.slab.as_slice()[d.offset + s..d.offset + s + 2];
                let raw = [sl[0], sl[1]];
                let val = if name.ends_with("_be") {
                    u16::from_be_bytes(raw)
                } else {
                    u16::from_le_bytes(raw)
                };
                Ok(Value::Int(val as i64))
            }
            "read_u32_be" | "read_u32_le" => {
                want(name, &args, 1)?;
                let s =
                    misc::check_slab_span(&args[0], 4, d.len, &format!("arena_slice.{}", name))?;
                let g = d.buf.inner.lock().unwrap();
                let sl = &g.slab.as_slice()[d.offset + s..d.offset + s + 4];
                let raw = [sl[0], sl[1], sl[2], sl[3]];
                let val = if name.ends_with("_be") {
                    u32::from_be_bytes(raw)
                } else {
                    u32::from_le_bytes(raw)
                };
                Ok(Value::Int(val as i64))
            }
            "read_i32_be" | "read_i32_le" => {
                want(name, &args, 1)?;
                let s =
                    misc::check_slab_span(&args[0], 4, d.len, &format!("arena_slice.{}", name))?;
                let g = d.buf.inner.lock().unwrap();
                let sl = &g.slab.as_slice()[d.offset + s..d.offset + s + 4];
                let raw = [sl[0], sl[1], sl[2], sl[3]];
                let val = if name.ends_with("_be") {
                    i32::from_be_bytes(raw)
                } else {
                    i32::from_le_bytes(raw)
                };
                Ok(Value::Int(val as i64))
            }
            "read_i64_be" | "read_i64_le" => {
                want(name, &args, 1)?;
                let s =
                    misc::check_slab_span(&args[0], 8, d.len, &format!("arena_slice.{}", name))?;
                let g = d.buf.inner.lock().unwrap();
                let sl = &g.slab.as_slice()[d.offset + s..d.offset + s + 8];
                let raw = [sl[0], sl[1], sl[2], sl[3], sl[4], sl[5], sl[6], sl[7]];
                let val = if name.ends_with("_be") {
                    i64::from_be_bytes(raw)
                } else {
                    i64::from_le_bytes(raw)
                };
                Ok(Value::Int(val))
            }
            "read_u64_be" | "read_u64_le" => {
                want(name, &args, 1)?;
                let s =
                    misc::check_slab_span(&args[0], 8, d.len, &format!("arena_slice.{}", name))?;
                let g = d.buf.inner.lock().unwrap();
                let sl = &g.slab.as_slice()[d.offset + s..d.offset + s + 8];
                let raw = [sl[0], sl[1], sl[2], sl[3], sl[4], sl[5], sl[6], sl[7]];
                let val = if name.ends_with("_be") {
                    u64::from_be_bytes(raw)
                } else {
                    u64::from_le_bytes(raw)
                };
                Ok(Value::Int(val as i64))
            }
            "read_f64_be" | "read_f64_le" => {
                want(name, &args, 1)?;
                let s =
                    misc::check_slab_span(&args[0], 8, d.len, &format!("arena_slice.{}", name))?;
                let g = d.buf.inner.lock().unwrap();
                let sl = &g.slab.as_slice()[d.offset + s..d.offset + s + 8];
                let raw = [sl[0], sl[1], sl[2], sl[3], sl[4], sl[5], sl[6], sl[7]];
                let val = if name.ends_with("_be") {
                    f64::from_be_bytes(raw)
                } else {
                    f64::from_le_bytes(raw)
                };
                Ok(Value::Float(val))
            }
            "write_u16_be" | "write_u16_le" | "write_u32_be" | "write_u32_le" | "write_i32_be"
            | "write_i32_le" | "write_i64_be" | "write_i64_le" | "write_u64_be"
            | "write_u64_le" | "write_f64_be" | "write_f64_le" => {
                let who = format!("arena_slice.{}", name);
                want(&who, &args, 2)?;
                let be = name.ends_with("_be");
                let width: usize = if name.contains("16") {
                    2
                } else if name.contains("32") {
                    4
                } else {
                    8
                };
                let pos = misc::check_slab_span(&args[0], width, d.len, &who)?;
                let mut g = d.buf.inner.lock().unwrap();
                let dst = &mut g.slab.as_mut_slice()[d.offset + pos..d.offset + pos + width];
                if name.starts_with("write_u16_") {
                    let v = want_int(&args[1], &who)?;
                    if !(0..=65535).contains(&v) {
                        return Err(format!("{}: value {} out of u16 range (0..=65535)", who, v));
                    }
                    let b = if be {
                        (v as u16).to_be_bytes()
                    } else {
                        (v as u16).to_le_bytes()
                    };
                    dst.copy_from_slice(&b);
                } else if name.starts_with("write_u32_") {
                    let v = want_int(&args[1], &who)?;
                    if !(0..=4_294_967_295).contains(&v) {
                        return Err(format!(
                            "{}: value {} out of u32 range (0..=4294967295)",
                            who, v
                        ));
                    }
                    let b = if be {
                        (v as u32).to_be_bytes()
                    } else {
                        (v as u32).to_le_bytes()
                    };
                    dst.copy_from_slice(&b);
                } else if name.starts_with("write_i32_") {
                    let v = want_int(&args[1], &who)?;
                    if !(i32::MIN as i64..=i32::MAX as i64).contains(&v) {
                        return Err(format!(
                            "{}: value {} out of i32 range ({}..={})",
                            who,
                            v,
                            i32::MIN,
                            i32::MAX
                        ));
                    }
                    let b = if be {
                        (v as i32).to_be_bytes()
                    } else {
                        (v as i32).to_le_bytes()
                    };
                    dst.copy_from_slice(&b);
                } else if name.starts_with("write_i64_") {
                    let v = want_int(&args[1], &who)?;
                    let b = if be { v.to_be_bytes() } else { v.to_le_bytes() };
                    dst.copy_from_slice(&b);
                } else if name.starts_with("write_u64_") {
                    let v = want_int(&args[1], &who)?;
                    let b = if be {
                        (v as u64).to_be_bytes()
                    } else {
                        (v as u64).to_le_bytes()
                    };
                    dst.copy_from_slice(&b);
                } else {
                    let v = misc::parse_f64_arg(&args[1], &who)?;
                    let b = if be { v.to_be_bytes() } else { v.to_le_bytes() };
                    dst.copy_from_slice(&b);
                }
                Ok(Value::Null)
            }
            _ => Err(format!("arena_slice has no method '{}'", name)),
        },
        other => Err(format!(
            "{} values have no methods",
            crate::value::type_name(other)
        )),
    }
}

/// Higher-order list methods. `items` is a snapshot taken by the caller.
/// The callback is invoked through the engine-specific `CallbackHost`.
/// `receiver` is the list the method was called on, when there is one — the
/// in-place variants (`sort_by`) write their result back into it. It is only
/// used AFTER the last callback returns, so no lock is ever held across a
/// call back into Spid3r.
pub fn list_callback_method(
    host: &mut dyn CallbackHost,
    receiver: Option<&Value>,
    items: &[Value],
    name: &str,
    args: &[Value],
) -> Result<Value, String> {
    match name {
        "map" => {
            let f = want_fn(name, args, 1)?.clone();
            let out = items
                .iter()
                .map(|it| host.call_callback(&f, vec![it.clone()]))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(make_list(out))
        }
        "filter" => {
            let f = want_fn(name, args, 1)?.clone();
            let mut out = Vec::new();
            for it in items {
                let keep = host.call_callback(&f, vec![it.clone()])?;
                if crate::value::truthy(&keep) {
                    out.push(it.clone());
                }
            }
            Ok(make_list(out))
        }
        "reduce" => {
            let f = want_fn(name, args, 2)?.clone();
            let mut acc = args[0].clone();
            for it in items {
                acc = host.call_callback(&f, vec![acc, it.clone()])?;
            }
            Ok(acc)
        }
        "for_each" => {
            let f = want_fn(name, args, 1)?.clone();
            for it in items {
                host.call_callback(&f, vec![it.clone()])?;
            }
            Ok(Value::Null)
        }
        "all" => {
            let f = want_fn(name, args, 1)?.clone();
            for it in items {
                let ok = host.call_callback(&f, vec![it.clone()])?;
                if !crate::value::truthy(&ok) {
                    return Ok(Value::Bool(false));
                }
            }
            Ok(Value::Bool(true))
        }
        "any" => {
            let f = want_fn(name, args, 1)?.clone();
            for it in items {
                let ok = host.call_callback(&f, vec![it.clone()])?;
                if crate::value::truthy(&ok) {
                    return Ok(Value::Bool(true));
                }
            }
            Ok(Value::Bool(false))
        }
        "sort_by" | "sorted_by" => {
            let f = want_fn(name, args, 1)?.clone();
            // Sort a permutation of the snapshot, not the snapshot's own
            // order: the comparator is arbitrary Spid3r code (it can call
            // back into this same list), so it must run with no lock held.
            let mut order: Vec<usize> = (0..items.len()).collect();
            let mut scratch = vec![0usize; items.len()];
            // A boolean comparator answers only "is `a` less than `b`"; it has
            // no way to say "equal". So when the first answer is `false` the
            // mirror question is asked too, which separates `a > b` from
            // `a == b`. Without that, `false` would have to be read as
            // "greater" and equal elements would come out reversed (and an
            // always-false comparator would reverse the whole list).
            let mut cmp = |ia: usize, ib: usize| -> Result<_, String> {
                let first = host.call_callback(&f, vec![items[ia].clone(), items[ib].clone()])?;
                if !matches!(first, Value::Bool(false)) {
                    return seq::comparator_ordering(name, &first);
                }
                let mirror = host.call_callback(&f, vec![items[ib].clone(), items[ia].clone()])?;
                match &mirror {
                    Value::Bool(false) => Ok(std::cmp::Ordering::Equal),
                    Value::Bool(true) => Ok(std::cmp::Ordering::Greater),
                    other => seq::comparator_ordering(name, other),
                }
            };
            seq::merge_sort_indices(&mut order, &mut scratch, &mut cmp)?;
            // `cmp`'s borrow of `host` ends here; nothing below touches it.
            let sorted = seq::permuted(items, &order);
            if name == "sorted_by" {
                return Ok(make_list(sorted));
            }
            // In-place: the write-back happens after the last comparator call,
            // so it cannot deadlock against the list the comparator mutated.
            match receiver {
                Some(Value::List(d)) | Some(Value::VecDyn(d)) => {
                    d.lock().unwrap().set_items(sorted);
                    Ok(Value::Null)
                }
                _ => Err("sort_by needs a list receiver".to_string()),
            }
        }
        "sort_by_key" | "sorted_by_key" => {
            // LB-15: sort a list of maps/instances by field/key name, or any list
            // by a key-extractor callback `fn(x) -> key`.
            want(name, args, 1)?;
            let keys: Vec<Value> = if crate::value::is_callable(&args[0]) {
                let f = args[0].clone();
                let mut ks = Vec::with_capacity(items.len());
                for it in items {
                    ks.push(host.call_callback(&f, vec![it.clone()])?);
                }
                ks
            } else {
                let key_val = &args[0];
                let map_key = crate::value::as_map_key(key_val)?;
                let field_str = match key_val {
                    Value::Str(s) => Some(s.as_ref()),
                    _ => None,
                };
                let mut ks = Vec::with_capacity(items.len());
                for it in items {
                    let extracted = match it {
                        Value::Map(m) => {
                            let guard = crate::value::lock_ref(m);
                            match guard.find(&map_key) {
                                Some(i) => guard.get_value_at(i).unwrap().clone(),
                                None => return Err(missing_map_key_key(&map_key)),
                            }
                        }
                        Value::Instance(inst) => {
                            let fname = field_str.ok_or_else(|| {
                                format!("{name}: string key required for class instances")
                            })?;
                            let ib = inst.lock().unwrap();
                            match ib
                                .class
                                .slot_index
                                .get(fname)
                                .copied()
                                .and_then(|i| ib.slots.get(i))
                            {
                                Some(v) => v.clone(),
                                None => {
                                    return Err(format!(
                                        "instance of {} has no field '{}'",
                                        ib.class.name, fname
                                    ))
                                }
                            }
                        }
                        Value::VInstance(inst) => {
                            let fname = field_str.ok_or_else(|| {
                                format!("{name}: string key required for class instances")
                            })?;
                            let ib = crate::value::lock_ref(inst);
                            match ib
                                .class
                                .slot_index
                                .get(fname)
                                .copied()
                                .and_then(|i| ib.slots.get(i))
                            {
                                Some(v) => v.clone(),
                                None => {
                                    return Err(format!(
                                        "instance of {} has no field '{}'",
                                        ib.class.name, fname
                                    ))
                                }
                            }
                        }
                        Value::CInstance(inst) => {
                            let fname = field_str.ok_or_else(|| {
                                format!("{name}: string key required for class instances")
                            })?;
                            let ib = inst.lock().unwrap();
                            match ib
                                .class
                                .slot_index
                                .get(fname)
                                .copied()
                                .and_then(|i| ib.slots.get(i))
                            {
                                Some(v) => v.clone(),
                                None => {
                                    return Err(format!(
                                        "instance of {} has no field '{}'",
                                        ib.class.name, fname
                                    ))
                                }
                            }
                        }
                        other => {
                            return Err(format!(
                                "{name}: expected map or class instance element, found {}",
                                super::type_name(other)
                            ));
                        }
                    };
                    ks.push(extracted);
                }
                ks
            };
            let order = seq::argsort_indices(&keys)?;
            let sorted = seq::permuted(items, &order);
            if name == "sorted_by_key" {
                return Ok(make_list(sorted));
            }
            match receiver {
                Some(Value::List(d)) | Some(Value::VecDyn(d)) => {
                    d.lock().unwrap().set_items(sorted);
                    Ok(Value::Null)
                }
                _ => Err("sort_by_key needs a list receiver".to_string()),
            }
        }
        "argsort" => {
            if !args.is_empty() {
                return Err(format!("argsort expects 0 arguments, got {}", args.len()));
            }
            let order = seq::argsort_indices(items)?;
            Ok(make_list(
                order
                    .into_iter()
                    .map(|i| Value::Int(i as i64))
                    .collect::<Vec<_>>(),
            ))
        }
        _ => Err(unknown(name, "list")),
    }
}

// ------------------------------------------------------------ string method

#[inline]
pub fn string_method_thin(
    s: &crate::value::ThinArcStr,
    name: &str,
    args: &[Value],
) -> Result<Value, String> {
    string_method_inner(s.as_str(), Some(s.is_ascii_fast()), name, args)
}

pub fn string_method(s: &str, name: &str, args: &[Value]) -> Result<Value, String> {
    string_method_inner(s, None, name, args)
}

/// String methods. VAL-02: `len`, `slice`, and `index_of` use **Unicode
/// scalar (char) indices**, not UTF-8 byte offsets; use `byte_len` /
/// `utf8_bytes` when byte units are required.
fn string_method_inner(
    s: &str,
    ascii_hint: Option<bool>,
    name: &str,
    args: &[Value],
) -> Result<Value, String> {
    match name {
        "len" => {
            want(name, args, 0)?;
            let is_ascii = ascii_hint.unwrap_or_else(|| s.is_ascii());
            let n = if is_ascii { s.len() } else { s.chars().count() };
            Ok(Value::Int(n as i64))
        }
        "is_empty" => {
            want(name, args, 0)?;
            Ok(Value::Bool(s.is_empty()))
        }
        "slice" => {
            if args.is_empty() || args.len() > 2 {
                return Err(format!(
                    "slice expects 1 or 2 arguments, got {}",
                    args.len()
                ));
            }
            let a = want_index(&args[0], "string.slice")?;
            let is_ascii = ascii_hint.unwrap_or_else(|| s.is_ascii());
            if is_ascii {
                let len = s.len();
                let b = if args.len() == 2 {
                    want_index(&args[1], "string.slice")?
                } else {
                    len
                };
                if a > b || b > len {
                    return Err(format!(
                        "slice range {}..{} out of bounds for length {}",
                        a, b, len
                    ));
                }
                return Ok(Value::Str((&s[a..b]).into()));
            }
            let b_opt = if args.len() == 2 {
                Some(want_index(&args[1], "string.slice")?)
            } else {
                None
            };
            let mut byte_a = if a == 0 { Some(0) } else { None };
            let mut byte_b = if b_opt == Some(0) { Some(0) } else { None };
            let mut char_len = 0usize;
            let need_a = a > 0;
            let need_b = b_opt.is_some_and(|b| b > 0);
            for (ci, (idx, ch)) in s.char_indices().enumerate() {
                let next_byte = idx + ch.len_utf8();
                let next_ci = ci + 1;
                if next_ci == a {
                    byte_a = Some(next_byte);
                }
                if b_opt == Some(next_ci) {
                    byte_b = Some(next_byte);
                }
                char_len = next_ci;
                // Both slice boundaries resolved: stop instead of walking the
                // rest of the string (the bounds check below needs no more).
                if (!need_a || byte_a.is_some()) && (!need_b || byte_b.is_some()) {
                    break;
                }
            }
            let b = b_opt.unwrap_or(char_len);
            if a > b || b > char_len {
                return Err(format!(
                    "slice range {}..{} out of bounds for length {}",
                    a, b, char_len
                ));
            }
            let sa = byte_a.unwrap_or(s.len());
            let sb = byte_b.unwrap_or(s.len());
            Ok(Value::Str((&s[sa..sb]).into()))
        }
        "__slice" => {
            want(name, args, 2)?;
            let is_ascii = ascii_hint.unwrap_or_else(|| s.is_ascii());
            if is_ascii {
                let len = s.len();
                let a = resolve_opt_slice_bound(&args[0], len, 0, "slice")?;
                let b = resolve_opt_slice_bound(&args[1], len, len, "slice")?;
                if a >= b {
                    return Ok(Value::Str("".into()));
                }
                return Ok(Value::Str((&s[a..b]).into()));
            }
            let char_len = s.chars().count();
            let a = resolve_opt_slice_bound(&args[0], char_len, 0, "slice")?;
            let b = resolve_opt_slice_bound(&args[1], char_len, char_len, "slice")?;
            if a >= b {
                return Ok(Value::Str("".into()));
            }
            let mut byte_a = if a == 0 { 0 } else { s.len() };
            let mut byte_b = s.len();
            for (ci, (idx, ch)) in s.char_indices().enumerate() {
                let next_ci = ci + 1;
                if next_ci == a {
                    byte_a = idx + ch.len_utf8();
                }
                if next_ci == b {
                    byte_b = idx + ch.len_utf8();
                    break;
                }
            }
            Ok(Value::Str((&s[byte_a..byte_b]).into()))
        }
        "upper" | "lower" => {
            want(name, args, 0)?;
            Ok(Value::Str(
                if name == "upper" {
                    s.to_uppercase()
                } else {
                    s.to_lowercase()
                }
                .into(),
            ))
        }
        "trim" => {
            want(name, args, 0)?;
            Ok(Value::Str(s.trim().into()))
        }
        "split" => {
            want(name, args, 1)?;
            let sep = want_str(&args[0], "string.split")?;
            let items: Vec<Value> = if sep.is_empty() {
                s.chars()
                    .map(|c| Value::Str(crate::value::ThinArcStr::from_char(c)))
                    .collect()
            } else if sep.len() == 1 {
                let delim = sep.as_bytes()[0];
                let bytes = s.as_bytes();
                let mut out = Vec::new();
                let mut pos = 0usize;
                while let Some(rel) = crate::stdlib::swar::find_byte(&bytes[pos..], delim) {
                    out.push(Value::Str(s[pos..pos + rel].into()));
                    pos += rel + 1;
                }
                out.push(Value::Str(s[pos..].into()));
                out
            } else {
                let bytes = s.as_bytes();
                let sep_bytes = sep.as_bytes();
                let mut out = Vec::new();
                let mut pos = 0usize;
                while let Some(rel) = crate::stdlib::swar::find_subslice(&bytes[pos..], sep_bytes) {
                    out.push(Value::Str(s[pos..pos + rel].into()));
                    pos += rel + sep_bytes.len();
                }
                out.push(Value::Str(s[pos..].into()));
                out
            };
            Ok(make_list(items))
        }
        "contains" => {
            want(name, args, 1)?;
            let sub = want_str(&args[0], "string.contains")?;
            Ok(Value::Bool(
                crate::stdlib::swar::find_subslice(s.as_bytes(), sub.as_bytes()).is_some(),
            ))
        }
        "starts_with" => {
            want(name, args, 1)?;
            let p = want_str(&args[0], "string.starts_with")?;
            Ok(Value::Bool(s.starts_with(&p)))
        }
        "ends_with" => {
            want(name, args, 1)?;
            let p = want_str(&args[0], "string.ends_with")?;
            Ok(Value::Bool(s.ends_with(&p)))
        }
        "index_of" => {
            want(name, args, 1)?;
            let sub = want_str(&args[0], "string.index_of")?;
            let is_ascii = ascii_hint.unwrap_or_else(|| s.is_ascii());
            let found = crate::stdlib::swar::find_subslice(s.as_bytes(), sub.as_bytes());
            // ASCII: byte offset == char index, no prefix scan needed.
            let pos = if is_ascii {
                found.map(|b| b as i64).unwrap_or(-1)
            } else {
                found.map(|b| s[..b].chars().count() as i64).unwrap_or(-1)
            };
            Ok(Value::Int(pos))
        }
        "replace" => {
            want(name, args, 2)?;
            let from = want_str(&args[0], "string.replace")?;
            let to = want_str(&args[1], "string.replace")?;
            crate::budget::charge_active_budget_bytes(s.len())?;
            if from.is_empty() {
                if !to.is_empty() {
                    let count = s.chars().count() + 1;
                    let out_bytes = count
                        .checked_mul(to.len())
                        .and_then(|d| s.len().checked_add(d))
                        .ok_or_else(|| "out of memory: replace result size overflow".to_string())?;
                    crate::budget::check_alloc_fast(out_bytes)?;
                    crate::budget::charge_active_budget_bytes(out_bytes.saturating_sub(s.len()))?;
                }
                return Ok(Value::Str(s.replace(&from, &to).into()));
            }
            let h = s.as_bytes();
            let f = from.as_bytes();
            let Some(first) = crate::stdlib::swar::find_subslice(h, f) else {
                return Ok(Value::Str(s.into()));
            };
            if to.len() > from.len() {
                let delta = to.len() - from.len();
                let mut count = 1usize;
                let mut scan = first + f.len();
                while let Some(rel) = crate::stdlib::swar::find_subslice(&h[scan..], f) {
                    count += 1;
                    scan += rel + f.len();
                }
                let out_bytes = count
                    .checked_mul(delta)
                    .and_then(|d| s.len().checked_add(d))
                    .ok_or_else(|| "out of memory: replace result size overflow".to_string())?;
                crate::budget::check_alloc_fast(out_bytes)?;
                crate::budget::charge_active_budget_bytes(out_bytes.saturating_sub(s.len()))?;
            }
            let mut out = String::with_capacity(s.len());
            out.push_str(&s[..first]);
            out.push_str(&to);
            let mut pos = first + f.len();
            while let Some(rel) = crate::stdlib::swar::find_subslice(&h[pos..], f) {
                out.push_str(&s[pos..pos + rel]);
                out.push_str(&to);
                pos += rel + f.len();
            }
            out.push_str(&s[pos..]);
            Ok(Value::Str(out.into()))
        }
        "repeat" => {
            want(name, args, 1)?;
            let n = want_int(&args[0], "string.repeat")?;
            if n < 0 {
                return Err("repeat count must be non-negative".to_string());
            }
            const MAX_STR_BYTES: usize = 64 * 1024 * 1024;
            let count = usize::try_from(n).map_err(|_| "repeat count is too large".to_string())?;
            let total_bytes = s
                .len()
                .checked_mul(count)
                .filter(|&b| b <= MAX_STR_BYTES)
                .ok_or_else(|| "repeat result exceeds maximum string size".to_string())?;
            crate::budget::charge_active_budget_bytes(total_bytes)?;
            crate::budget::check_single_allocation(total_bytes)?;
            Ok(Value::Str(s.repeat(count).into()))
        }
        "ltrim" => {
            want(name, args, 0)?;
            Ok(Value::Str(s.trim_start().into()))
        }
        "rtrim" => {
            want(name, args, 0)?;
            Ok(Value::Str(s.trim_end().into()))
        }
        "reverse" => {
            want(name, args, 0)?;
            Ok(Value::Str(s.chars().rev().collect::<String>().into()))
        }
        "chars" => {
            want(name, args, 0)?;
            Ok(make_list(
                s.chars()
                    .map(|c| Value::Str(crate::value::ThinArcStr::from_char(c)))
                    .collect(),
            ))
        }
        "byte_len" => {
            // LANG-F3: exact UTF-8 byte length (unlike `len(s)` which counts Unicode scalar values).
            want(name, args, 0)?;
            Ok(Value::Int(s.len() as i64))
        }
        "utf8_bytes" | "to_bytes" => {
            // LB-06: encode string to raw UTF-8 bytes.
            want(name, args, 0)?;
            Ok(Value::Bytes(super::new_acyclic_ref(s.as_bytes().to_vec())))
        }
        "latin1_bytes" => {
            // LB-06: encode string to ISO-8859-1 / Latin-1 bytes (rejecting codepoints > 0xFF).
            want(name, args, 0)?;
            let mut out = Vec::with_capacity(s.len());
            for ch in s.chars() {
                let cp = ch as u32;
                if cp > 0xFF {
                    return Err(format!(
                        "string.latin1_bytes: character '{}' (U+{:04X}) is outside Latin-1 range (U+0000..=U+00FF)",
                        ch, cp
                    ));
                }
                out.push(cp as u8);
            }
            Ok(Value::Bytes(super::new_acyclic_ref(out)))
        }
        "pad_left" | "pad_right" => {
            if args.len() != 2 {
                return Err(format!(
                    "{} expects a width and a pad string, got {} argument(s)",
                    name,
                    args.len()
                ));
            }
            let width_i64 = want_int(&args[0], &format!("string.{}", name))?;
            if width_i64 < 0 {
                return Err(format!("{} width must be non-negative", name));
            }
            const MAX_PAD_CHARS: usize = 16 * 1024 * 1024;
            let width = usize::try_from(width_i64)
                .ok()
                .filter(|&w| w <= MAX_PAD_CHARS)
                .ok_or_else(|| format!("{} width exceeds maximum string size", name))?;
            let pad = want_str(&args[1], &format!("string.{}", name))?;
            if pad.is_empty() {
                return Err(format!("{}.pad string must not be empty", name));
            }
            let len = s.chars().count();
            if len >= width {
                return Ok(Value::Str(s.into()));
            }
            let pad_chars = width - len;
            let est_bytes = s
                .len()
                .saturating_add(pad_chars.saturating_mul(pad.len().max(1)));
            crate::budget::check_alloc_fast(est_bytes)?;
            let fill: String = pad.chars().cycle().take(pad_chars).collect();
            Ok(Value::Str(
                if name == "pad_left" {
                    format!("{}{}", fill, s)
                } else {
                    format!("{}{}", s, fill)
                }
                .into(),
            ))
        }
        "format" => {
            // `format("a={} b={}", x, y)` - `{}` placeholders are filled left
            // to right with display forms; `{{`/`}}` escape braces. A
            // placeholder may also carry a precision, `"{:.2}"`, which renders
            // its number with exactly that many fractional digits.
            let mut out = String::new();
            let mut it = args.iter();
            let mut chars = s.chars().peekable();
            while let Some(c) = chars.next() {
                match c {
                    '{' if chars.peek() == Some(&'{') => {
                        chars.next();
                        out.push('{');
                    }
                    '}' if chars.peek() == Some(&'}') => {
                        chars.next();
                        out.push('}');
                    }
                    '{' => {
                        let mut spec = String::new();
                        let mut closed = false;
                        for c2 in chars.by_ref() {
                            if c2 == '}' {
                                closed = true;
                                break;
                            }
                            // ':' and '.' are only meaningful as the start of
                            // a `:.N` precision; anything else still has to be
                            // a literal name character.
                            if !c2.is_ascii_alphanumeric()
                                && c2 != '_'
                                && !(c2 == ':' && spec.is_empty())
                                && !(c2 == '.' && spec.starts_with(':'))
                            {
                                return Err("format: placeholders must be '{}' or escape as '{{'"
                                    .to_string());
                            }
                            spec.push(c2);
                        }
                        if !closed {
                            return Err("format: unclosed '{' placeholder".to_string());
                        }
                        let v = match it.next() {
                            Some(v) => v,
                            None => {
                                return Err("format: more placeholders than arguments".to_string())
                            }
                        };
                        out.push_str(&format_one_placeholder(&spec, v)?);
                    }
                    '}' => {
                        return Err("format: unexpected '}' (escape as '}}')".to_string());
                    }
                    other => out.push(other),
                }
            }
            if it.next().is_some() {
                return Err("format: more arguments than placeholders".to_string());
            }
            Ok(Value::Str(out.into()))
        }
        _ => Err(unknown(name, "string")),
    }
}

/// Highest precision `{:.N}` accepts. Sixteen digits is past the point where a
/// `f64` carries information, and it keeps a typo like `{:.99}` a diagnostic.
const MAX_FORMAT_PRECISION: usize = 15;

/// Render one `format` placeholder. `spec` is the text between the braces, so
/// `{}` gives `""`, `{:.2}` / `{:.2f}` gives fixed-point, `{:.2e}` / `{:.2E}`
/// gives scientific notation, `{:.4g}` gives general notation, and `{name}`
/// fills positionally (`LB-44`).
fn format_one_placeholder(spec: &str, v: &Value) -> Result<String, String> {
    if spec == ":e" || spec == ":E" {
        let num = match v {
            Value::Int(i) => *i as f64,
            Value::Float(f) => *f,
            other => {
                return Err(format!(
                    "format: '{}' expects a number, found {}",
                    spec,
                    type_name(other)
                ))
            }
        };
        return Ok(if spec == ":e" {
            format!("{:e}", num)
        } else {
            format!("{:E}", num)
        });
    }
    match spec.strip_prefix(":.") {
        Some(rest) => {
            let (digits, mode) = match rest.as_bytes().last().copied() {
                Some(b'f' | b'e' | b'E' | b'g' | b'G') => {
                    (&rest[..rest.len() - 1], rest.as_bytes()[rest.len() - 1])
                }
                _ => (rest, b'f'),
            };
            let n: usize = digits.parse().map_err(|_| {
                format!(
                    "format: ':.{}' is not a precision (expected ':.0' through ':.{}')",
                    rest, MAX_FORMAT_PRECISION
                )
            })?;
            if n > MAX_FORMAT_PRECISION {
                return Err(format!(
                    "format: precision ':.{}' is above the maximum ':.{}'",
                    n, MAX_FORMAT_PRECISION
                ));
            }
            // An int is widened so the precision applies to it too: the whole
            // point of a fixed precision is a stable number of decimals.
            let num = match v {
                Value::Int(i) => *i as f64,
                Value::Float(f) => *f,
                other => {
                    return Err(format!(
                        "format: ':.{}' expects a number, found {}",
                        rest,
                        type_name(other)
                    ))
                }
            };
            match mode {
                b'e' => Ok(format!("{:.*e}", n, num)),
                b'E' => Ok(format!("{:.*E}", n, num)),
                b'g' | b'G' => {
                    let sig = n.max(1);
                    let a = num.abs();
                    if !num.is_finite() {
                        Ok(format!("{}", num))
                    } else if a != 0.0 && (a < 1e-4 || a >= 10f64.powi(sig as i32)) {
                        let s = if mode == b'g' {
                            format!("{:.*e}", sig - 1, num)
                        } else {
                            format!("{:.*E}", sig - 1, num)
                        };
                        Ok(s)
                    } else {
                        let exp = if a == 0.0 { 0 } else { a.log10().floor() as i32 };
                        let frac = (sig as i32 - 1 - exp).max(0) as usize;
                        let s = format!("{:.*}", frac, num);
                        if s.contains('.') {
                            Ok(s.trim_end_matches('0').trim_end_matches('.').to_string())
                        } else {
                            Ok(s)
                        }
                    }
                }
                _ => Ok(format!("{:.*}", n, num)),
            }
        }
        // Anything else keeps the historical behavior (display form), except
        // that a stray ':' or '.' is now reported instead of being ignored.
        None if spec.contains(':') || spec.contains('.') => Err(format!(
            "format: '{{{}}}' is not a valid placeholder (expected '{{}}', '{{:.N}}', '{{:.Ne}}', or '{{:.Ng}}')",
            spec
        )),
        None => Ok(crate::value::display_value(v).to_string()),
    }
}

// Validates that the last of `n` arguments is a callable value.
fn want_fn<'a>(meth: &str, args: &'a [Value], n: usize) -> Result<&'a Value, String> {
    if args.len() != n {
        return Err(format!(
            "{} expects {} argument(s), got {}",
            meth,
            n,
            args.len()
        ));
    }
    let f = &args[n - 1];
    match f {
        Value::Function(_)
        | Value::Native(_)
        | Value::NativeClosure(_)
        | Value::VFunc(_)
        | Value::Cfn(_) => Ok(f),
        other => Err(format!(
            "{} expects a function, found {}",
            meth,
            crate::value::type_name(other)
        )),
    }
}

// -------------------------------------------------- option/result/task/etc.

fn option_method(
    host: &mut dyn CallbackHost,
    o: Option<&Value>,
    name: &str,
    args: &[Value],
) -> Result<Value, String> {
    match name {
        // Combinators. They take a callback, so they live here rather than in
        // the value layer's pure helpers.
        "map" => {
            let f = want_fn(name, args, 1)?.clone();
            match o {
                Some(v) => Ok(Value::some(host.call_callback(&f, vec![v.clone()])?)),
                None => Ok(Value::Option(None)),
            }
        }
        "and_then" => {
            let f = want_fn(name, args, 1)?.clone();
            match o {
                Some(v) => host.call_callback(&f, vec![v.clone()]),
                None => Ok(Value::Option(None)),
            }
        }
        "ok_or" => {
            want(name, args, 1)?;
            match o {
                Some(v) => Ok(Value::ok(v.clone())),
                None => Ok(Value::err(args[0].clone())),
            }
        }
        "unwrap_or_else" => {
            let f = want_fn(name, args, 1)?.clone();
            match o {
                Some(v) => Ok(v.clone()),
                None => host.call_callback(&f, Vec::new()),
            }
        }
        "flatten" => {
            want(name, args, 0)?;
            match o {
                Some(Value::Option(inner)) => Ok(Value::Option(inner.clone())),
                _ => Ok(Value::Option(None)),
            }
        }
        "is_some" => {
            want(name, args, 0)?;
            Ok(Value::Bool(o.is_some()))
        }
        "is_none" => {
            want(name, args, 0)?;
            Ok(Value::Bool(o.is_none()))
        }
        "unwrap" => {
            want(name, args, 0)?;
            match o {
                Some(v) => Ok(v.clone()),
                None => Err("unwrap on none".to_string()),
            }
        }
        "unwrap_or" => {
            want(name, args, 1)?;
            Ok(match o {
                Some(v) => v.clone(),
                None => args[0].clone(),
            })
        }
        _ => Err(format!(
            "option has no method '{}' (available: is_some, is_none, unwrap, unwrap_or, unwrap_or_else, map, and_then, ok_or, flatten)",
            name
        )),
    }
}

fn result_method(
    host: &mut dyn CallbackHost,
    r: Result<&Value, &Value>,
    name: &str,
    args: &[Value],
) -> Result<Value, String> {
    match name {
        "map" => {
            let f = want_fn(name, args, 1)?.clone();
            match r {
                Ok(v) => Ok(Value::ok(host.call_callback(&f, vec![v.clone()])?)),
                Err(e) => Ok(Value::err(e.clone())),
            }
        }
        "map_err" => {
            let f = want_fn(name, args, 1)?.clone();
            match r {
                Ok(v) => Ok(Value::ok(v.clone())),
                Err(e) => Ok(Value::err(host.call_callback(&f, vec![e.clone()])?)),
            }
        }
        "and_then" => {
            let f = want_fn(name, args, 1)?.clone();
            match r {
                Ok(v) => host.call_callback(&f, vec![v.clone()]),
                Err(e) => Ok(Value::err(e.clone())),
            }
        }
        "unwrap_or_else" => {
            let f = want_fn(name, args, 1)?.clone();
            match r {
                Ok(v) => Ok(v.clone()),
                Err(e) => host.call_callback(&f, vec![e.clone()]),
            }
        }
        "flatten" => {
            want(name, args, 0)?;
            match r {
                Ok(Value::Result(inner)) => Ok(Value::Result(inner.clone())),
                Ok(v) => Ok(Value::ok(v.clone())),
                Err(e) => Ok(Value::err(e.clone())),
            }
        }
        "is_ok" => {
            want(name, args, 0)?;
            Ok(Value::Bool(r.is_ok()))
        }
        "is_err" => {
            want(name, args, 0)?;
            Ok(Value::Bool(r.is_err()))
        }
        "unwrap" => {
            want(name, args, 0)?;
            match r {
                Ok(v) => Ok(v.clone()),
                Err(e) => Err(format!("unwrap on err({})", crate::value::display_value(e))),
            }
        }
        "unwrap_err" => {
            want(name, args, 0)?;
            match r {
                Err(e) => Ok(e.clone()),
                Ok(v) => Err(format!(
                    "unwrap_err on ok({})",
                    crate::value::display_value(v)
                )),
            }
        }
        "unwrap_or" => {
            want(name, args, 1)?;
            Ok(match r {
                Ok(v) => v.clone(),
                Err(_) => args[0].clone(),
            })
        }
        _ => Err(format!(
            "result has no method '{}' (available: is_ok, is_err, unwrap, unwrap_err, unwrap_or, unwrap_or_else, map, map_err, and_then, flatten)",
            name
        )),
    }
}

fn task_method(t: &crate::sched::TaskHandle, name: &str, args: &[Value]) -> Result<Value, String> {
    match name {
        "is_done" => {
            want(name, args, 0)?;
            Ok(Value::Bool(t.is_done()))
        }
        "status" => {
            want(name, args, 0)?;
            Ok(Value::Str(t.status().into()))
        }
        "cancel" => {
            want(name, args, 0)?;
            // Requests cancellation: the task stops at its next cancellation
            // point and its result becomes the error "task cancelled".
            // Returns true when the request was accepted (the task was still
            // running), false when it had already finished.
            Ok(Value::Bool(t.cancel()))
        }
        "join" => {
            want(name, args, 0)?;
            // Same contract as `await`: returns the task's value; a failed
            // task raises its error to the caller. A task that failed by
            // throwing a user value stashes it here so the engine's
            // method-call seam can rebind the original value in `catch`
            // (audit A-9).
            match t.join() {
                Ok(v) => Ok(v),
                Err(msg) => {
                    crate::sched::stash_error_thrown(t.thrown_value());
                    Err(msg)
                }
            }
        }
        _ => Err(unknown(name, "task")),
    }
}

fn channel_method(c: &Arc<ChannelData>, name: &str, args: Vec<Value>) -> Result<Value, String> {
    match name {
        "send" => {
            want(name, &args, 1)?;
            c.send_checked(args.into_iter().next().unwrap())?;
            Ok(Value::Null)
        }
        "try_send" => {
            want(name, &args, 1)?;
            let sent = c.try_send(args.into_iter().next().unwrap())?;
            Ok(Value::Bool(sent))
        }
        "capacity" => {
            want(name, &args, 0)?;
            Ok(Value::Int(c.capacity() as i64))
        }
        "recv" => {
            want(name, &args, 0)?;
            // A cancelled task stops here instead of waiting forever.
            c.recv_checked()
        }
        "try_recv" => {
            want(name, &args, 0)?;
            Ok(match c.try_recv() {
                Some(v) => Value::some(v),
                None => Value::Option(None),
            })
        }
        "close" => {
            want(name, &args, 0)?;
            c.close();
            Ok(Value::Null)
        }
        "is_closed" => {
            want(name, &args, 0)?;
            Ok(Value::Bool(c.is_closed()))
        }
        "len" => {
            want(name, &args, 0)?;
            Ok(Value::Int(c.len() as i64))
        }
        "is_empty" => {
            want(name, &args, 0)?;
            Ok(Value::Bool(c.is_empty()))
        }
        _ => Err(unknown(name, "channel")),
    }
}

fn mutex_method(
    host: &mut dyn CallbackHost,
    m: &Arc<MutexData>,
    name: &str,
    args: &[Value],
) -> Result<Value, String> {
    match name {
        "lock" => {
            want(name, args, 0)?;
            m.lock()
        }
        "unlock" => {
            want(name, args, 0)?;
            m.unlock();
            Ok(Value::Null)
        }
        "set" | "store" => {
            want(name, args, 1)?;
            m.set(args[0].clone())?;
            Ok(Value::Null)
        }
        "with" => {
            want(name, args, 1)?;
            let current = m.lock()?;
            let _guard = crate::sched::MutexGuardToken::new(Arc::clone(m));
            let next = host.call_callback(&args[0], vec![current])?;
            m.set_locked(next.clone());
            Ok(next)
        }
        "query" => {
            want(name, args, 1)?;
            let current = m.lock()?;
            let _guard = crate::sched::MutexGuardToken::new(Arc::clone(m));
            host.call_callback(&args[0], vec![current])
        }
        _ => Err(unknown(name, "mutex")),
    }
}

fn rwlock_callback_takes_zero_args(cb: &Value) -> bool {
    match cb {
        Value::Function(f) => !f.proto.is_variadic && f.proto.params.is_empty(),
        Value::VFunc(f) => f.arity == 0,
        Value::Cfn(c) => c.arity == 0,
        _ => false,
    }
}

fn rwlock_method(
    host: &mut dyn CallbackHost,
    rw: &Arc<RwLockData>,
    name: &str,
    args: &[Value],
) -> Result<Value, String> {
    match name {
        "read_lock" => {
            want(name, args, 0)?;
            rw.read_lock()
        }
        "read_unlock" => {
            want(name, args, 0)?;
            rw.read_unlock()?;
            Ok(Value::Null)
        }
        "write_lock" => {
            want(name, args, 0)?;
            rw.write_lock()
        }
        "write_unlock" => {
            want(name, args, 0)?;
            rw.write_unlock()?;
            Ok(Value::Null)
        }
        "try_read_lock" => {
            want(name, args, 0)?;
            Ok(Value::Bool(rw.try_read_lock()))
        }
        "try_write_lock" => {
            want(name, args, 0)?;
            Ok(Value::Bool(rw.try_write_lock()))
        }
        "get" | "load" => {
            want(name, args, 0)?;
            rw.get()
        }
        "set" | "store" => {
            want(name, args, 1)?;
            rw.set(args[0].clone())?;
            Ok(Value::Null)
        }
        "with_read" => {
            want(name, args, 1)?;
            let current = rw.read_lock()?;
            let _guard = crate::sched::MutexGuardToken::new_rw_read(Arc::clone(rw));
            let cb_args = if rwlock_callback_takes_zero_args(&args[0]) {
                Vec::new()
            } else {
                vec![current]
            };
            host.call_callback(&args[0], cb_args)
        }
        "with_write" => {
            want(name, args, 1)?;
            let current = rw.write_lock()?;
            let _guard = crate::sched::MutexGuardToken::new_rw_write(Arc::clone(rw));
            let cb_args = if rwlock_callback_takes_zero_args(&args[0]) {
                Vec::new()
            } else {
                vec![current]
            };
            host.call_callback(&args[0], cb_args)
        }
        _ => Err(unknown(name, "rwlock")),
    }
}

fn atomic_int_method(
    a: &std::sync::atomic::AtomicI64,
    name: &str,
    args: &[Value],
) -> Result<Value, String> {
    use std::sync::atomic::Ordering::SeqCst;
    match name {
        "load" => {
            want(name, args, 0)?;
            Ok(Value::Int(a.load(SeqCst)))
        }
        "store" => {
            want(name, args, 1)?;
            let v = want_int(&args[0], "atomic_int.store")?;
            a.store(v, SeqCst);
            Ok(Value::Null)
        }
        "cas" => {
            want(name, args, 2)?;
            let expected = want_int(&args[0], "atomic_int.cas")?;
            let new = want_int(&args[1], "atomic_int.cas")?;
            Ok(Value::Bool(
                a.compare_exchange(expected, new, SeqCst, SeqCst).is_ok(),
            ))
        }
        "exchange" => {
            want(name, args, 1)?;
            let v = want_int(&args[0], "atomic_int.exchange")?;
            Ok(Value::Int(a.swap(v, SeqCst)))
        }
        "fetch_add" => {
            want(name, args, 1)?;
            let d = want_int(&args[0], "atomic_int.fetch_add")?;
            Ok(Value::Int(a.fetch_add(d, SeqCst)))
        }
        "fetch_sub" => {
            want(name, args, 1)?;
            let d = want_int(&args[0], "atomic_int.fetch_sub")?;
            Ok(Value::Int(a.fetch_sub(d, SeqCst)))
        }
        "fetch_or" => {
            want(name, args, 1)?;
            let d = want_int(&args[0], "atomic_int.fetch_or")?;
            Ok(Value::Int(a.fetch_or(d, SeqCst)))
        }
        "fetch_and" => {
            want(name, args, 1)?;
            let d = want_int(&args[0], "atomic_int.fetch_and")?;
            Ok(Value::Int(a.fetch_and(d, SeqCst)))
        }
        _ => Err(unknown(name, "atomic_int")),
    }
}

// -------------------------------------------------------------- indexing

/// `obj[idx]` reads. Supported on list, vec, tuple, string (char), matrix
/// (row-major linear index), hash_table, and map (as `get`).
pub fn index_get(obj: &Value, idx: &Value) -> Result<Value, String> {
    match obj {
        Value::List(d) | Value::VecDyn(d) => {
            let d = d.lock().unwrap();
            let i = seq::resolve_index(idx, d.len(), "index")?;
            Ok(d.get(i).unwrap())
        }
        Value::Tuple(t) => {
            let t = t.lock().unwrap();
            let i = seq::resolve_index(idx, t.len(), "index")?;
            Ok(t[i].clone())
        }
        Value::Str(s) => match idx {
            Value::Int(raw) => s.index_char_str(*raw).map(Value::Str),
            other => Err(format!(
                "index expects an integer index, found {}",
                crate::value::type_name(other)
            )),
        },
        Value::Matrix(m) => {
            let m = m.lock().unwrap();
            let i = want_index(idx, "index")?;
            match m.data.get(i) {
                Some(v) => Ok(Value::Float(*v)),
                None => Err(format!(
                    "index {} out of bounds for {}x{} matrix ({} cells)",
                    i,
                    m.rows,
                    m.cols,
                    m.rows * m.cols
                )),
            }
        }
        Value::Vector(v) => {
            let v = v.lock().unwrap();
            let i = misc::resolve_vector_index(idx, v.data.len(), "index")?;
            Ok(Value::Float(v.data[i]))
        }
        Value::Bytes(b) => {
            let b = b.lock().unwrap();
            let i = misc::resolve_bytes_index(idx, b.len(), "bytes index")?;
            Ok(Value::Int(b[i] as i64))
        }
        Value::IoBuf(b) => {
            let g = b.inner.lock().unwrap();
            let i = misc::resolve_bytes_index(idx, g.len, "iobuf index")?;
            Ok(Value::Int(g.slab.as_slice()[i] as i64))
        }
        Value::ArenaSlice(s) => {
            let i = misc::resolve_bytes_index(idx, s.len, "arena_slice index")?;
            let g = s.buf.inner.lock().unwrap();
            Ok(Value::Int(g.slab.as_slice()[s.offset + i] as i64))
        }
        Value::ListView(v) => {
            let i = want_int(idx, "list_view index")?;
            let g = v.data.lock().unwrap();
            let phys = v.resolve_physical(i, g.len())?;
            Ok(g.get(phys).unwrap())
        }
        Value::HashTable(h) => {
            let h = h.lock().unwrap();
            let k = as_map_key(idx)?;
            h.get(&k)
        }
        Value::Map(d) => {
            let d = crate::value::lock_ref(d);
            if let Value::Str(s) = idx {
                return match d.get_str(s.as_ref()) {
                    Some(v) => Ok(v.clone()),
                    None => Err(missing_map_key_str(s.as_ref())),
                };
            }
            let k = as_map_key(idx)?;
            match d.find(&k) {
                Some(i) => Ok(d.get_value_at(i).unwrap().clone()),
                None => Err(missing_map_key_key(&k)),
            }
        }
        Value::FixedArray(d) => {
            let d = d.lock().unwrap();
            let i = want_index(idx, "fixed_array index")?;
            d.items.get(i).cloned().ok_or_else(|| {
                format!(
                    "index {} out of bounds for fixed_array of length {}",
                    i,
                    d.items.len()
                )
            })
        }
        Value::WeakMap(d) => {
            let mut d = d.lock().unwrap();
            match d.get_entry(idx)? {
                Some(v) => Ok(v),
                None => Err("key not found in weak_map".to_string()),
            }
        }
        other => Err(format!("{} does not support indexing", type_name(other))),
    }
}

/// Canonical missing-key diagnostic for string keys on a map (`LB-05`).
pub fn missing_map_key_str(key: &str) -> String {
    format!("missing key '{}' on map", key)
}

/// Canonical missing-key diagnostic for any `MapKey` (`LB-05`).
pub fn missing_map_key_key(key: &MapKey) -> String {
    match key {
        MapKey::Str(s) => missing_map_key_str(s.as_ref()),
        other => format!("missing key {} on map", other.display()),
    }
}

/// Canonical missing-key diagnostic for integer map keys (`LB-05`).
pub fn missing_map_key_int(n: i64) -> String {
    format!("missing key {} on map", n)
}

/// `obj[idx] = v` writes. Supported on list, vec, matrix, and hash_table.
/// Tuples reject assignment on purpose.
pub fn index_set(obj: &Value, idx: &Value, v: Value) -> Result<(), String> {
    match obj {
        Value::List(d) | Value::VecDyn(d) => {
            let non_scalar = !seq::is_non_recursive_scalar(&v);
            if non_scalar {
                seq::track_if_untracked(&v);
            }
            let mut need_track = false;
            {
                let mut guard = d.lock().unwrap();
                let i = seq::resolve_index(idx, guard.len(), "index")?;
                if non_scalar && !guard.gc_tracked {
                    guard.gc_tracked = true;
                    need_track = true;
                }
                guard.set_item(i, v);
            }
            if need_track {
                crate::value::gc::track(d.clone());
            }
            Ok(())
        }
        Value::Matrix(m) => {
            let mut m = m.lock().unwrap();
            let i = want_index(idx, "index")?;
            match m.data.get_mut(i) {
                Some(slot) => {
                    let n = want_num(&v, "matrix index assignment")?;
                    *slot = n;
                    Ok(())
                }
                None => Err(format!(
                    "index {} out of bounds for {}x{} matrix ({} cells)",
                    i,
                    m.rows,
                    m.cols,
                    m.rows * m.cols
                )),
            }
        }
        Value::Vector(vec_ref) => {
            let mut vec_guard = vec_ref.lock().unwrap();
            let i = misc::resolve_vector_index(idx, vec_guard.data.len(), "index")?;
            let n = want_num(&v, "vector index assignment")?;
            vec_guard.data[i] = n;
            Ok(())
        }
        Value::Bytes(b) => {
            let mut b = b.lock().unwrap();
            let i = misc::resolve_bytes_index(idx, b.len(), "bytes index")?;
            let val = want_int(&v, "bytes index assignment")?;
            if !(0..=255).contains(&val) {
                return Err(format!("byte value must be between 0 and 255, got {}", val));
            }
            b[i] = val as u8;
            Ok(())
        }
        Value::IoBuf(b) => {
            let mut g = b.inner.lock().unwrap();
            let i = want_index(idx, "iobuf index")?;
            let cap = g.slab.capacity();
            if i >= cap {
                return Err(format!("iobuf index {} out of capacity {}", i, cap));
            }
            let val = want_int(&v, "iobuf index assignment")?;
            if !(0..=255).contains(&val) {
                return Err(format!("byte value must be between 0 and 255, got {}", val));
            }
            g.slab.as_mut_slice()[i] = val as u8;
            if i + 1 > g.len {
                g.len = i + 1;
            }
            Ok(())
        }
        Value::ArenaSlice(s) => {
            let i = misc::resolve_bytes_index(idx, s.len, "arena_slice index")?;
            let val = want_int(&v, "arena_slice index assignment")?;
            if !(0..=255).contains(&val) {
                return Err(format!("byte value must be between 0 and 255, got {}", val));
            }
            let mut g = s.buf.inner.lock().unwrap();
            g.slab.as_mut_slice()[s.offset + i] = val as u8;
            Ok(())
        }
        Value::ListView(lv) => {
            let i = want_int(idx, "list_view index")?;
            let non_scalar = !seq::is_non_recursive_scalar(&v);
            if non_scalar {
                seq::track_if_untracked(&v);
            }
            let mut need_track = false;
            {
                let mut guard = lv.data.lock().unwrap();
                let phys = lv.resolve_physical(i, guard.len())?;
                if non_scalar && !guard.gc_tracked {
                    guard.gc_tracked = true;
                    need_track = true;
                }
                guard.set_item(phys, v);
            }
            if need_track {
                crate::value::gc::track(lv.data.clone());
            }
            Ok(())
        }
        Value::HashTable(h) => {
            let mut h = h.lock().unwrap();
            let k = as_map_key(idx)?;
            h.set(k, v)?;
            Ok(())
        }
        Value::Map(d) => {
            // `m[k] = v` is documented (docs/DATA_STRUCTURES.md) as an alias
            // for `m.set(k, v)`; MapData::set keeps insertion order and
            // validates the key type itself.
            let non_scalar = !seq::is_non_recursive_scalar(&v);
            if non_scalar {
                seq::track_if_untracked(&v);
            }
            let mut need_track = false;
            {
                let mut guard = d.lock().unwrap();
                guard.method("set", &[idx.clone(), v])?;
                if !guard.gc_tracked
                    && (non_scalar
                        || (guard.len() >= 256 && crate::budget::active_mem_cap_mb() > 0))
                {
                    guard.gc_tracked = true;
                    need_track = true;
                }
            }
            if need_track {
                crate::value::gc::track(d.clone());
            }
            Ok(())
        }
        Value::FixedArray(d) => {
            let mut d = d.lock().unwrap();
            let i = want_index(idx, "fixed_array index")?;
            let len = d.items.len();
            let slot = d.items.get_mut(i).ok_or_else(|| {
                format!(
                    "index {} out of bounds for fixed_array of length {}",
                    i, len
                )
            })?;
            *slot = v;
            Ok(())
        }
        Value::WeakMap(d) => {
            let mut d = d.lock().unwrap();
            d.set_entry(idx, v)
        }
        Value::Tuple(_) => Err("tuple is immutable: index assignment fails".to_string()),
        other => Err(format!(
            "{} does not support index assignment",
            type_name(other)
        )),
    }
}

// -------------------------------------------------------------- iteration

/// Values produced by `for x in <expr>`, in each structure's natural order.
///
/// Returns `true` when `v` is a `stdlib/gen.matrix` generator map (`DX-1`).
pub fn is_generator_map(v: &Value) -> bool {
    match v {
        Value::Map(m) => crate::value::with_ref(m, |g| {
            matches!(g.get_str("__spid3r_gen"), Some(Value::Bool(true)))
        }),
        _ => false,
    }
}

/// Pull the next yielded value from a generator map (`DX-1`). Returns
/// `Ok(None)` when exhausted or already closed. Releases the map lock before
/// blocking on channel receive/ack send.
pub fn gen_pull_next(v: &Value) -> Result<Option<Value>, String> {
    let Value::Map(m) = v else {
        return Err(format!(
            "gen_pull_next: expected generator, found {}",
            type_name(v)
        ));
    };
    let (closed, out_ch, ack_ch) = crate::value::with_ref(m, |g| {
        if matches!(g.get_str("closed"), Some(Value::Bool(true))) {
            return Ok((true, None, None));
        }
        let out_ch = match g.get_str("out") {
            Some(Value::Channel(c)) => Arc::clone(c),
            _ => return Err("gen.next() on malformed generator (missing 'out')".to_string()),
        };
        let ack_ch = match g.get_str("ack") {
            Some(Value::Channel(c)) => Arc::clone(c),
            _ => return Err("gen.next() on malformed generator (missing 'ack')".to_string()),
        };
        Ok((false, Some(out_ch), Some(ack_ch)))
    })?;
    if closed {
        return Ok(None);
    }
    let out_ch = out_ch.unwrap();
    let ack_ch = ack_ch.unwrap();
    let item = out_ch.recv_checked()?;
    if matches!(item, Value::Null) {
        m.with_mut(|g| {
            let _ = g.try_set_str_fast("closed", Value::Bool(true));
        });
        return Ok(None);
    }
    ack_ch.send_checked(Value::Bool(true))?;
    Ok(Some(item))
}

/// Close an abandoned generator map idempotently (`DX-1`), unwinding its
/// spawned producer task so no parked task lingers until drain.
pub fn gen_close(v: &Value) -> Result<(), String> {
    let Value::Map(m) = v else {
        return Ok(());
    };
    let channels = m.with_mut(|g| {
        if matches!(g.get_str("closed"), Some(Value::Bool(true))) {
            return Ok(None);
        }
        let _ = g.try_set_str_fast("closed", Value::Bool(true));
        let cancel_ch = match g.get_str("cancel") {
            Some(Value::Channel(c)) => Arc::clone(c),
            _ => return Err("gen.close() on malformed generator (missing 'cancel')".to_string()),
        };
        let ack_ch = match g.get_str("ack") {
            Some(Value::Channel(c)) => Arc::clone(c),
            _ => return Err("gen.close() on malformed generator (missing 'ack')".to_string()),
        };
        let out_ch = match g.get_str("out") {
            Some(Value::Channel(c)) => Arc::clone(c),
            _ => return Err("gen.close() on malformed generator (missing 'out')".to_string()),
        };
        Ok(Some((cancel_ch, ack_ch, out_ch)))
    })?;
    let Some((cancel_ch, ack_ch, out_ch)) = channels else {
        return Ok(());
    };
    cancel_ch.send_checked(Value::Bool(true))?;
    ack_ch.send_checked(Value::Bool(true))?;
    loop {
        let item = out_ch.recv_checked()?;
        if matches!(item, Value::Null) {
            return Ok(());
        }
        ack_ch.send_checked(Value::Bool(true))?;
    }
}

/// Lock discipline (audit F3/p01): every arm that deep-clones items first
/// snapshots the contents under the container's lock and releases it before
/// any `deep_clone` recursion. An item can be (or reach, through a cycle) the
/// container itself, and `deep_clone` re-locks container mutexes — holding a
/// lock across the recursion deadlocked the loop forever.
pub fn iter_values(v: &Value) -> Result<Vec<Value>, String> {
    match v {
        Value::List(d) | Value::VecDyn(d) => {
            let items = d.lock().unwrap().clone_items();
            Ok(items.iter().map(deep_clone).collect())
        }
        Value::Stack(d) => {
            let items = d.lock().unwrap().items.clone();
            Ok(items.iter().rev().map(deep_clone).collect())
        }
        Value::Queue(d) => {
            let items = d.lock().unwrap().items.clone();
            Ok(items.iter().map(deep_clone).collect())
        }
        Value::Deque(d) => {
            let items = d.lock().unwrap().items.clone();
            Ok(items.iter().map(deep_clone).collect())
        }
        Value::Set(d) => {
            let items = d.lock().unwrap().items.clone();
            Ok(items.iter().map(deep_clone).collect())
        }
        Value::Ring(d) => {
            let items = d.lock().unwrap().items.clone();
            Ok(items.iter().map(deep_clone).collect())
        }
        Value::FixedArray(d) => {
            let items = d.lock().unwrap().items.clone();
            Ok(items.iter().map(deep_clone).collect())
        }
        Value::Tuple(t) => {
            let items = t.lock().unwrap().clone();
            Ok(items.iter().map(deep_clone).collect())
        }
        Value::Map(d) => Ok(d
            .lock()
            .unwrap()
            .iter_entries()
            .map(|(k, _)| k.to_value())
            .collect()),
        Value::Bst(d) => {
            let items = d.lock().unwrap().inorder();
            Ok(items.iter().map(deep_clone).collect())
        }
        Value::BinTree(d) => {
            let items = d.lock().unwrap().level_order();
            Ok(items.iter().map(deep_clone).collect())
        }
        Value::Heap(d) => {
            let items = d.lock().unwrap().items.clone();
            Ok(items.iter().map(deep_clone).collect())
        }
        Value::Graph(d) => {
            let nodes = d.lock().unwrap().nodes.clone();
            Ok(nodes.iter().map(deep_clone).collect())
        }
        Value::HashTable(d) => {
            let d = d.lock().unwrap();
            let mut out = Vec::new();
            for b in &d.buckets {
                for (k, _) in b {
                    out.push(key_to_value(k));
                }
            }
            Ok(out)
        }
        Value::Trie(d) => {
            let words = d.lock().unwrap().all_words();
            Ok(words.into_iter().map(|w| Value::Str(w.into())).collect())
        }
        Value::Vector(d) => {
            let items = d.lock().unwrap().data.clone();
            Ok(items.into_iter().map(Value::Float).collect())
        }
        Value::Bytes(d) => {
            let items = d.lock().unwrap().clone();
            Ok(items.into_iter().map(|b| Value::Int(b as i64)).collect())
        }
        Value::ListView(v) => v.snapshot(),
        Value::Bag(d) => {
            let counts = d.lock().unwrap().counts.clone();
            let mut out = Vec::new();
            for (v, n) in &counts {
                for _ in 0..*n {
                    out.push(deep_clone(v));
                }
            }
            Ok(out)
        }
        Value::Str(s) => {
            if s.is_ascii_fast() {
                Ok(s.as_bytes()
                    .iter()
                    .map(|&b| Value::Str(crate::value::ThinArcStr::from_ascii_byte(b)))
                    .collect())
            } else {
                Ok(s.chars()
                    .map(|c| Value::Str(crate::value::ThinArcStr::from_char(c)))
                    .collect())
            }
        }
        Value::LinkedList(d) | Value::SinglyList(d) | Value::DoublyList(d) => {
            // to_vec() walks the nodes under the list lock and returns shallow
            // (Arc-cheap) value clones; the guard drops with the statement, so
            // the deep clones below re-lock nothing that is still held.
            let vals = d.lock().unwrap().to_vec();
            Ok(vals.iter().map(deep_clone).collect())
        }
        other => Err(format!(
            "{} is not iterable",
            crate::value::type_name(other)
        )),
    }
}

/// Construct a zero-copy `ListView` from a `List`, `VecDyn`, or existing
/// `ListView` (`LB-33`). Accepts `(offset[, len[, stride]])` (or 0 args for a
/// full-length view with `offset=0, stride=1`).
pub fn list_view_from_args(obj: &Value, args: &[Value]) -> Result<Value, String> {
    if args.len() > 3 {
        return Err(format!(
            "view expects 0 to 3 arguments (offset[, len[, stride]]), got {}",
            args.len()
        ));
    }
    let offset = if args.is_empty() {
        0
    } else {
        want_int(&args[0], "view offset")?
    };
    let len = if args.len() >= 2 {
        match &args[1] {
            Value::Null => None,
            v => Some(want_int(v, "view length")?),
        }
    } else {
        None
    };
    let stride = if args.len() >= 3 {
        want_int(&args[2], "view stride")?
    } else {
        1
    };
    match obj {
        Value::List(d) | Value::VecDyn(d) => {
            let lv = crate::value::ListViewData::from_list(d.clone(), offset, len, stride)?;
            Ok(Value::ListView(Arc::new(lv)))
        }
        Value::ListView(parent) => {
            let lv = parent.sub_view(offset, len, stride)?;
            Ok(Value::ListView(Arc::new(lv)))
        }
        other => Err(format!(
            "view_of expects a list or list_view, found {}",
            type_name(other)
        )),
    }
}

fn list_view_method(
    v: &Arc<crate::value::ListViewData>,
    name: &str,
    args: &[Value],
) -> Result<Value, String> {
    match name {
        "len" => {
            if !args.is_empty() {
                return Err(format!(
                    "list_view.len expects 0 arguments, got {}",
                    args.len()
                ));
            }
            Ok(Value::Int(v.len as i64))
        }
        "is_empty" => {
            if !args.is_empty() {
                return Err(format!(
                    "list_view.is_empty expects 0 arguments, got {}",
                    args.len()
                ));
            }
            Ok(Value::Bool(v.len == 0))
        }
        "is_view" => {
            if !args.is_empty() {
                return Err(format!(
                    "list_view.is_view expects 0 arguments, got {}",
                    args.len()
                ));
            }
            Ok(Value::Bool(true))
        }
        "offset" => {
            if !args.is_empty() {
                return Err(format!(
                    "list_view.offset expects 0 arguments, got {}",
                    args.len()
                ));
            }
            Ok(Value::Int(v.offset as i64))
        }
        "stride" => {
            if !args.is_empty() {
                return Err(format!(
                    "list_view.stride expects 0 arguments, got {}",
                    args.len()
                ));
            }
            Ok(Value::Int(v.stride as i64))
        }
        "get" => {
            if args.len() != 1 {
                return Err(format!(
                    "list_view.get expects 1 argument, got {}",
                    args.len()
                ));
            }
            let i = want_int(&args[0], "list_view.get")?;
            let g = v.data.lock().unwrap();
            let phys = v.resolve_physical(i, g.len())?;
            Ok(g.get(phys).unwrap())
        }
        "set" => {
            if args.len() != 2 {
                return Err(format!(
                    "list_view.set expects 2 arguments, got {}",
                    args.len()
                ));
            }
            let val = args[1].clone();
            index_set(&Value::ListView(v.clone()), &args[0], val)?;
            Ok(Value::Null)
        }
        "view" => list_view_from_args(&Value::ListView(v.clone()), args),
        "slice" => {
            if args.is_empty() || args.len() > 2 {
                return Err(format!(
                    "list_view.slice expects 1 or 2 arguments, got {}",
                    args.len()
                ));
            }
            let start = want_int(&args[0], "list_view.slice")?;
            let len_i = v.len as i64;
            let s = if start < 0 {
                (len_i + start).max(0)
            } else {
                start.min(len_i)
            };
            let e = if args.len() == 2 {
                let end = want_int(&args[1], "list_view.slice")?;
                if end < 0 {
                    (len_i + end).max(0)
                } else {
                    end.min(len_i)
                }
            } else {
                len_i
            };
            let new_len = (e - s).max(0);
            let sub = v.sub_view(s, Some(new_len), 1)?;
            Ok(Value::ListView(Arc::new(sub)))
        }
        "to_list" => {
            if !args.is_empty() {
                return Err(format!(
                    "list_view.to_list expects 0 arguments, got {}",
                    args.len()
                ));
            }
            let items = v.snapshot()?;
            Ok(seq::make_list(items))
        }
        "first" => {
            if !args.is_empty() {
                return Err(format!(
                    "list_view.first expects 0 arguments, got {}",
                    args.len()
                ));
            }
            if v.len == 0 {
                return Err("list_view is empty".to_string());
            }
            let g = v.data.lock().unwrap();
            let phys = v.resolve_physical(0, g.len())?;
            Ok(g.get(phys).unwrap())
        }
        "last" => {
            if !args.is_empty() {
                return Err(format!(
                    "list_view.last expects 0 arguments, got {}",
                    args.len()
                ));
            }
            if v.len == 0 {
                return Err("list_view is empty".to_string());
            }
            let g = v.data.lock().unwrap();
            let phys = v.resolve_physical(v.len as i64 - 1, g.len())?;
            Ok(g.get(phys).unwrap())
        }
        "contains" => {
            if args.len() != 1 {
                return Err(format!(
                    "list_view.contains expects 1 argument, got {}",
                    args.len()
                ));
            }
            let items = v.snapshot()?;
            Ok(Value::Bool(
                items
                    .iter()
                    .any(|x| crate::value::values_equal(x, &args[0])),
            ))
        }
        "index_of" => {
            if args.len() != 1 {
                return Err(format!(
                    "list_view.index_of expects 1 argument, got {}",
                    args.len()
                ));
            }
            let items = v.snapshot()?;
            let idx = items
                .iter()
                .position(|x| crate::value::values_equal(x, &args[0]))
                .map(|i| i as i64)
                .unwrap_or(-1);
            Ok(Value::Int(idx))
        }
        _ => Err(format!("list_view has no method '{}'", name)),
    }
}

/// Length for the global `len()` function.
pub fn len_of(v: &Value) -> Result<usize, String> {
    match v {
        Value::List(d) | Value::VecDyn(d) => Ok(d.lock().unwrap().len()),
        Value::Stack(d) => Ok(d.lock().unwrap().items.len()),
        Value::Queue(d) => Ok(d.lock().unwrap().items.len()),
        Value::Deque(d) => Ok(d.lock().unwrap().items.len()),
        Value::Map(d) => Ok(d.lock().unwrap().len()),
        Value::Set(d) => Ok(d.lock().unwrap().items.len()),
        Value::Tuple(t) => Ok(t.lock().unwrap().len()),
        Value::Bst(d) => Ok(d.lock().unwrap().len),
        Value::BinTree(d) => Ok(d.lock().unwrap().len),
        Value::Heap(d) => Ok(d.lock().unwrap().items.len()),
        Value::PrioQueue(d) => Ok(d.lock().unwrap().items.len()),
        Value::Graph(d) => Ok(d.lock().unwrap().nodes.len()),
        Value::HashTable(d) => Ok(d.lock().unwrap().size),
        Value::Trie(d) => Ok(d.lock().unwrap().count),
        Value::Ring(d) => Ok(d.lock().unwrap().items.len()),
        Value::FixedArray(d) => Ok(d.lock().unwrap().items.len()),
        Value::WeakMap(d) => Ok(d.lock().unwrap().live_len()),
        Value::Matrix(d) => {
            let d = d.lock().unwrap();
            Ok(d.rows * d.cols)
        }
        Value::Vector(d) => Ok(d.lock().unwrap().data.len()),
        Value::Bytes(d) => Ok(d.lock().unwrap().len()),
        Value::IoBuf(d) => Ok(d.inner.lock().unwrap().len),
        Value::ArenaSlice(d) => Ok(d.len),
        Value::ListView(v) => Ok(v.len),
        Value::Channel(c) => Ok(c.len()),
        Value::Bag(d) => Ok(d.lock().unwrap().counts.iter().map(|(_, n)| *n).sum()),
        Value::LinkedList(d) | Value::SinglyList(d) | Value::DoublyList(d) => {
            Ok(d.lock().unwrap().len)
        }
        Value::Str(s) => Ok(s.char_len()),
        Value::Option(o) => Ok(if o.is_some() { 1 } else { 0 }),
        Value::Result(_) => {
            Err("value is a result; call .unwrap() or handle the error".to_string())
        }
        other => Err(format!("{} has no length", crate::value::type_name(other))),
    }
}
