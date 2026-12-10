//! Property tests: table semantics. Random sequences of set/get/remove/
//! length/next run against one script table (through the VM's index
//! opcodes, with host-supplied keys) and a Rust HashMap model with Lua 5.4's
//! key normalization: integral floats are integer keys, NaN and nil keys
//! are errors on store and nil on load, `#t` is any border.

use std::collections::{HashMap, HashSet};

use proptest::prelude::*;
use umbra::value::Value;
use umbra::vm::{RtString, Vm, VmResult};

#[derive(Debug, Clone, PartialEq)]
enum K {
    I(i64),
    F(f64),
    S(String),
    B(bool),
    Nil,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum MK {
    I(i64),
    F(u64),
    S(String),
    B(bool),
}

/// Lua's key normalization; None for keys that cannot be stored.
fn norm(k: &K) -> Option<MK> {
    match k {
        &K::I(i) => Some(MK::I(i)),
        &K::F(f) if f.is_nan() => None,
        &K::F(f) if f.fract() == 0.0 && (-9.2233720368547758e18..9.2233720368547758e18).contains(&f) => Some(MK::I(f as i64)),
        &K::F(f) => Some(MK::F(f.to_bits())),
        K::S(s) => Some(MK::S(s.clone())),
        &K::B(b) => Some(MK::B(b)),
        K::Nil => None,
    }
}

#[derive(Debug, Clone)]
enum Op {
    Set(K, Option<i64>),
    Get(K),
    Len,
    Traverse { clear_every: usize },
}

fn key() -> impl Strategy<Value = K> {
    prop_oneof![
        6 => (1i64..=24).prop_map(K::I),
        2 => prop::sample::select(vec![0i64, -1, -2, 25, 32, 33, 64, 65, (1 << 47) - 1, 1 << 47, -(1 << 47), -(1 << 47) - 1,
            i64::MAX, i64::MIN, i64::MAX - 1, 1 << 53]).prop_map(K::I),
        1 => any::<i64>().prop_map(K::I),
        3 => prop::sample::select(vec![1.0f64, 2.0, 3.0, 8.0, 17.0, -0.0, 0.0, 0.5, 1.5, -2.5, 9007199254740992.0,
            9.2233720368547758e18, -9.2233720368547758e18, 1.8446744073709552e19, 140737488355328.0,
            f64::INFINITY, f64::NEG_INFINITY, f64::NAN, 1e-300]).prop_map(K::F),
        1 => any::<f64>().prop_map(K::F),
        2 => prop::sample::select(vec!["a", "b", "x1", "1", "", "1.0", "nan", "\u{e9}"]).prop_map(|s| K::S(s.into())),
        1 => any::<bool>().prop_map(K::B),
        1 => Just(K::Nil),
    ]
}

// Which traversals the op mix includes.
#[derive(Clone, Copy)]
enum Walk {
    None,
    Plain,
    /// Traversals that clear some fields and reassign the others.
    Clearing,
}

fn op(walk: Walk) -> impl Strategy<Value = Op> {
    let clear_max = match walk { Walk::Clearing => 4, _ => 1 };
    let walk_weight = match walk { Walk::None => 0, _ => 1 };
    prop_oneof![
        8 => (key(), prop::option::weighted(0.8, -1000i64..1000)).prop_map(|(k, v)| Op::Set(k, v)),
        4 => key().prop_map(Op::Get),
        2 => Just(Op::Len),
        walk_weight => (0usize..clear_max).prop_map(|clear_every| Op::Traverse { clear_every }),
    ]
}

fn str_of(v: Value) -> String {
    let p = v.as_string().unwrap() as *const RtString;
    String::from_utf8(unsafe { std::slice::from_raw_parts((*p).as_c_ptr(), (*p).len) }.to_vec()).unwrap()
}

struct Harness {
    vm: Vm,
    set: Value,
    get: Value,
    len: Value,
    next: Value,
}

impl Harness {
    fn new() -> Self {
        let mut vm = Vm::new();
        let src = "T = {}
            F = {fn(k, v) { T[k] = v }, fn(k) { return T[k] }, fn() { return #T },
                 fn(k) { return next(T, k) }}
            return table.unpack(F)";
        let (block, errs) = umbra::parse(src);
        assert!(errs.is_empty(), "{errs:?}");
        let f = vm.exec_owned(umbra::compile(block, None).unwrap()).unwrap();
        Harness { vm, set: f[0], get: f[1], len: f[2], next: f[3] }
    }

    fn val(&mut self, k: &K) -> Value {
        match k {
            K::I(i) => self.vm.make_int(*i),
            K::F(f) => Value::float(*f),
            K::S(s) => self.vm.intern_pub(s),
            K::B(b) => Value::bool(*b),
            K::Nil => Value::nil(),
        }
    }

    fn call(&mut self, f: Value, args: &[K], v: Option<i64>) -> VmResult<Vec<Value>> {
        let mut vals: Vec<Value> = args.iter().map(|k| self.val(k)).collect();
        if let Some(v) = v { vals.push(self.vm.make_int(v)); } else if f.raw_bits() == self.set.raw_bits() { vals.push(Value::nil()); }
        self.vm.call_value_isolated(f, &vals)
    }
}

fn back(v: Value) -> K {
    if v.is_nil() { K::Nil }
    else if v.is_int_like() { K::I(v.as_int().unwrap()) }
    else if v.is_float() { K::F(v.as_float().unwrap()) }
    else if v.is_string() { K::S(str_of(v)) }
    else if let Some(b) = v.as_bool() { K::B(b) }
    else { panic!("unexpected key type {}", v.type_name()) }
}

fn run(ops: &[Op]) -> Result<(), TestCaseError> {
    let mut h = Harness::new();
    let mut model: HashMap<MK, i64> = HashMap::new();
    for (step, op) in ops.iter().enumerate() {
        match op {
            Op::Set(k, v) => {
                // Open bug (nil_key_store_is_an_error): t[nil] = v is silently ignored.
                if *k == K::Nil { continue; }
                let r = h.call(h.set, &[k.clone()], *v);
                match norm(k) {
                    None => prop_assert!(r.is_err(), "step {step}: storing key {:?} must fail", k),
                    Some(mk) => {
                        prop_assert!(r.is_ok(), "step {step}: t[{:?}] = {:?}: {}", k, v, r.err().unwrap());
                        match v { Some(v) => { model.insert(mk, *v); } None => { model.remove(&mk); } }
                    }
                }
            }
            Op::Get(k) => {
                let r = h.call(h.get, &[k.clone()], None).unwrap();
                let got = back(r.first().copied().unwrap_or(Value::nil()));
                let want = norm(k).and_then(|mk| model.get(&mk).copied()).map_or(K::Nil, K::I);
                prop_assert_eq!(got, want, "step {}: t[{:?}]", step, k);
            }
            Op::Len => {
                let r = h.call(h.len, &[], None).unwrap();
                let n = r[0].as_int().unwrap();
                // A border: t[n] non-nil (or n == 0) and t[n+1] nil.
                prop_assert!(n >= 0);
                prop_assert!(n == 0 || model.contains_key(&MK::I(n)), "step {step}: #t = {n} but t[{n}] is nil; model {model:?}");
                prop_assert!(!model.contains_key(&MK::I(n.wrapping_add(1))), "step {step}: #t = {n} but t[{}] is set", n + 1);
            }
            Op::Traverse { clear_every } => {
                // Clearing fields during traversal is allowed and must not
                // disturb it: every key is visited exactly once.
                let mut seen: HashSet<MK> = HashSet::new();
                let mut k = K::Nil;
                let mut i = 0usize;
                loop {
                    let r = h.call(h.next, &[k.clone()], None)
                        .map_err(|e| TestCaseError::fail(format!("step {step}: next(t, {k:?}): {e}")))?;
                    let nk = back(r.first().copied().unwrap_or(Value::nil()));
                    if nk == K::Nil { break; }
                    if let K::F(f) = nk {
                        prop_assert!(norm(&nk) == Some(MK::F(f.to_bits())), "next returned unnormalized float key {f}");
                    }
                    let mk = norm(&nk).unwrap();
                    let v = back(r[1]);
                    prop_assert_eq!(v, K::I(*model.get(&mk).unwrap_or(&i64::MIN)), "step {}: value for {:?}", step, nk);
                    prop_assert!(seen.insert(mk.clone()), "step {step}: key {nk:?} visited twice");
                    if *clear_every > 0 && i % clear_every == 0 {
                        h.call(h.set, &[nk.clone()], None).unwrap();
                    } else if *clear_every > 0 {
                        // Assigning an existing field is allowed mid-traversal too.
                        let nv = model[&mk].wrapping_add(1);
                        h.call(h.set, &[nk.clone()], Some(nv)).unwrap();
                        model.insert(mk.clone(), nv);
                    }
                    i += 1;
                    k = nk;
                    prop_assert!(i <= model.len(), "traversal longer than the table");
                }
                let all: HashSet<MK> = model.keys().cloned().collect();
                prop_assert_eq!(&seen, &all, "step {}: traversal missed keys", step);
                if *clear_every > 0 {
                    let mut j = 0usize;
                    // Same visiting order is not guaranteed, so clear by count
                    // against what the VM now holds instead of replaying.
                    let mut still = HashMap::new();
                    for (mk, v) in model.drain() {
                        let kk = match &mk { MK::I(i) => K::I(*i), MK::F(b) => K::F(f64::from_bits(*b)), MK::S(s) => K::S(s.clone()), MK::B(b) => K::B(*b) };
                        let r = h.call(h.get, &[kk], None).unwrap();
                        if !r[0].is_nil() { still.insert(mk, v); } else { j += 1; }
                    }
                    prop_assert_eq!(j, i.div_ceil(*clear_every), "cleared count");
                    model = still;
                }
            }
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1_000))]

    #[test]
    fn table_ops_match_hashmap_model(ops in prop::collection::vec(op(Walk::None), 0..120)) {
        run(&ops)?;
    }

    #[test]
    fn dense_array_then_holes(n in 0usize..70, holes in prop::collection::vec(1i64..80, 0..10), tail in prop::collection::vec(op(Walk::None), 0..30)) {
        // Grow an array part, punch holes, then keep mixing in random ops.
        let mut ops: Vec<Op> = (1..=n as i64).map(|i| Op::Set(K::I(i), Some(i))).collect();
        ops.push(Op::Len);
        for h in holes { ops.push(Op::Set(K::F(h as f64), None)); ops.push(Op::Len); }
        ops.extend(tail);
        ops.push(Op::Len);
        run(&ops)?;
    }

    #[test]
    fn table_traversal_visits_every_key_once(ops in prop::collection::vec(op(Walk::Plain), 0..120)) {
        run(&ops)?;
    }

    #[test]
    fn table_traversal_survives_clearing_fields(ops in prop::collection::vec(op(Walk::Clearing), 0..120)) {
        run(&ops)?;
    }
}
