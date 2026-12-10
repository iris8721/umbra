//! The `math` library, including the per-VM `math.random` generator.

use super::*;

pub(crate) fn open(vm: &mut Vm) {
    let math_table_ptr = vm.gc.new_table();

    let v_math_floor = vm.make_cfn_val(|vm, args| {
        let v = args.first().copied().unwrap_or(Value::nil());
        if v.is_int_like() { return Ok(vec![v]); }
        let f = num_arg(v, "math.floor")?;
        Ok(vec![vm.num_value(float_to_int_or_float(f.floor()))])
    });
    let v_math_ceil = vm.make_cfn_val(|vm, args| {
        let v = args.first().copied().unwrap_or(Value::nil());
        if v.is_int_like() { return Ok(vec![v]); }
        let f = num_arg(v, "math.ceil")?;
        Ok(vec![vm.num_value(float_to_int_or_float(f.ceil()))])
    });
    let v_math_abs = vm.make_cfn_val(|vm, args| {
        let v = args.first().copied().unwrap_or(Value::nil());
        if v.is_int_like() { return Ok(vec![vm.make_int(v.as_int().unwrap().wrapping_abs())]); }
        let f = num_arg(v, "math.abs")?;
        Ok(vec![Value::float(f.abs())])
    });
    let v_math_sqrt = vm.make_cfn_val(|_, args| {
        let f = num_arg(args.first().copied().unwrap_or(Value::nil()), "math.sqrt")?;
        Ok(vec![Value::float(f.sqrt())])
    });
    // Lua 5.4 compares the arguments with `<` (lua_compare), no number
    // check beyond requiring one argument; the winner is the original value.
    let v_math_max = vm.make_cfn_val(|_, args| {
        let Some(&first) = args.first() else {
            return Err(VmError::RuntimeError("math.max: number expected, got no value".into()));
        };
        let mut best = first;
        for &v in &args[1..] {
            if value_lt(best, v)? { best = v; }
        }
        Ok(vec![best])
    });
    let v_math_min = vm.make_cfn_val(|_, args| {
        let Some(&first) = args.first() else {
            return Err(VmError::RuntimeError("math.min: number expected, got no value".into()));
        };
        let mut best = first;
        for &v in &args[1..] {
            if value_lt(v, best)? { best = v; }
        }
        Ok(vec![best])
    });
    let v_math_sin  = vm.make_cfn_val(|_, args| {
        Ok(vec![Value::float(num_arg(args.first().copied().unwrap_or(Value::nil()), "math.sin")?.sin())])
    });
    let v_math_cos  = vm.make_cfn_val(|_, args| {
        Ok(vec![Value::float(num_arg(args.first().copied().unwrap_or(Value::nil()), "math.cos")?.cos())])
    });
    let v_math_tan  = vm.make_cfn_val(|_, args| {
        Ok(vec![Value::float(num_arg(args.first().copied().unwrap_or(Value::nil()), "math.tan")?.tan())])
    });
    let v_math_exp  = vm.make_cfn_val(|_, args| {
        Ok(vec![Value::float(num_arg(args.first().copied().unwrap_or(Value::nil()), "math.exp")?.exp())])
    });
    let v_math_log = vm.make_cfn_val(|_, args| {
        let x = num_arg(args.first().copied().unwrap_or(Value::nil()), "math.log")?;
        let result = match args.get(1) {
            Some(&b) if !b.is_nil() => x.log(num_arg(b, "math.log")?),
            _ => x.ln(),
        };
        Ok(vec![Value::float(result)])
    });
    let v_math_modf = vm.make_cfn_val(|vm, args| {
        let v = args.first().copied().unwrap_or(Value::nil());
        if v.is_int_like() { return Ok(vec![v, Value::float(0.0)]); }
        let f = num_arg(v, "math.modf")?;
        // Lua returns the integral part as an integer when it fits.
        Ok(vec![vm.num_value(float_to_int_or_float(f.trunc())), Value::float(f.fract())])
    });
    let v_math_type = vm.make_cfn_val(|vm, args| {
        let v = args.first().copied().ok_or_else(||
            VmError::RuntimeError("math.type: bad argument #1 (value expected)".into()))?;
        if v.is_int_like() { return Ok(vec![vm.alloc_str("integer")]); }
        if v.is_float() { return Ok(vec![vm.alloc_str("float")]); }
        Ok(vec![Value::nil()])
    });
    #[expect(clippy::cast_possible_truncation, reason = "float-to-int conversions run only on values already checked to be in i64 range")]
    let v_math_tointeger = vm.make_cfn_val(|vm, args| {
        let v = args.first().copied().ok_or_else(||
            VmError::RuntimeError("math.tointeger: value expected".into()))?;
        // lua_tointegerx coerces numeric strings too.
        let v = if v.is_string() {
            // SAFETY: `v` is a string [live].
            match str_to_number(unsafe { string_ref(v) }) {
                Some(Num::Int(n)) => return Ok(vec![vm.make_int(n)]),
                Some(Num::Float(f)) => Value::float(f),
                None => return Ok(vec![Value::nil()]),
            }
        } else { v };
        if v.is_int_like() { return Ok(vec![v]); }
        if v.is_float() {
            let f = v.as_float().unwrap();
            // Bounds first: `f as i64` saturates, and i64::MAX as f64 is
            // exactly 2^63, so the round-trip check alone would wrongly
            // accept 2^63 (and any larger float) as i64::MAX.
            if (-9223372036854775808.0..9223372036854775808.0).contains(&f) {
                let i = f as i64;
                if i as f64 == f { return Ok(vec![vm.make_int(i)]); }
            }
        }
        Ok(vec![Value::nil()])
    });
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "the result is reduced modulo the requested range, which fits the target type")]
    let v_math_random = vm.make_cfn_val(|vm, args| {
        if args.len() > 2 {
            return Err(VmError::RuntimeError("math.random: wrong number of arguments".into()));
        }
        let r = splitmix64(vm.rng_state);
        vm.rng_state = r;
        match args.len() {
            0 => Ok(vec![Value::float((r >> 11) as f64 * (1.0_f64 / (1u64 << 53) as f64))]),
            1 => {
                let m = int_arg(args[0], "math.random")?;
                // m == 0 means "any bits", like Lua's project.
                if m == 0 { return Ok(vec![vm.make_int(r.cast_signed())]); }
                if m < 0 { return Err(VmError::RuntimeError("math.random: interval is empty".into())); }
                Ok(vec![vm.make_int(1 + (r % m.cast_unsigned()).cast_signed())])
            }
            _ => {
                let lo = int_arg(args[0], "math.random")?;
                let hi = int_arg(args[1], "math.random")?;
                if lo > hi { return Err(VmError::RuntimeError("math.random: interval is empty".into())); }
                // The full i64 span can't be a u64 range; Lua treats it
                // as "any bits" rather than erroring.
                if lo == i64::MIN && hi == i64::MAX {
                    return Ok(vec![vm.make_int(r.cast_signed())]);
                }
                let range = i128::from(hi) - i128::from(lo) + 1;
                Ok(vec![vm.make_int((i128::from(lo) + i128::from(r % range as u64)) as i64)])
            }
        }
    });
    let v_math_randomseed = vm.make_cfn_val(|vm, args| {
        let seed = match args.first() { None => 0, Some(&v) => int_arg(v, "math.randomseed")? };
        vm.rng_state = seed.cast_unsigned();
        Ok(vec![])
    });
    let v_math_fmod = vm.make_cfn_val(|vm, args| {
        let a = args.first().copied().unwrap_or(Value::nil());
        let b = args.get(1).copied().unwrap_or(Value::nil());
        if a.is_int_like() && b.is_int_like() {
            let (x, y) = (a.as_int().unwrap(), b.as_int().unwrap());
            if y == 0 { return Err(VmError::RuntimeError("math.fmod: zero divisor".into())); }
            return Ok(vec![vm.make_int(x.wrapping_rem(y))]);
        }
        let x = num_arg(a, "math.fmod")?;
        let y = num_arg(b, "math.fmod")?;
        Ok(vec![Value::float(x % y)])
    });
    let v_math_ult = vm.make_cfn_val(|_, args| {
        let a = int_arg(args.first().copied().unwrap_or(Value::nil()), "math.ult")?;
        let b = int_arg(args.get(1).copied().unwrap_or(Value::nil()), "math.ult")?;
        Ok(vec![Value::bool(a.cast_unsigned() < b.cast_unsigned())])
    });

    {
        // SAFETY: `math_table_ptr` is the table allocated above [live]; nothing else refers to it yet.
        let mt = unsafe { &mut *math_table_ptr.cast::<Table>() };
        let k = vm.intern("pi");          mt.raw_set(k, Value::float(std::f64::consts::PI), &mut vm.gc);
        let k = vm.intern("huge");        mt.raw_set(k, Value::float(f64::INFINITY), &mut vm.gc);
        let k = vm.intern("maxinteger");  let v = vm.make_int(i64::MAX); mt.raw_set(k, v, &mut vm.gc);
        let k = vm.intern("mininteger");  let v = vm.make_int(i64::MIN); mt.raw_set(k, v, &mut vm.gc);
        let k = vm.intern("floor");       mt.raw_set(k, v_math_floor, &mut vm.gc);
        let k = vm.intern("ceil");        mt.raw_set(k, v_math_ceil, &mut vm.gc);
        let k = vm.intern("abs");         mt.raw_set(k, v_math_abs, &mut vm.gc);
        let k = vm.intern("sqrt");        mt.raw_set(k, v_math_sqrt, &mut vm.gc);
        let k = vm.intern("max");         mt.raw_set(k, v_math_max, &mut vm.gc);
        let k = vm.intern("min");         mt.raw_set(k, v_math_min, &mut vm.gc);
        let k = vm.intern("sin");         mt.raw_set(k, v_math_sin, &mut vm.gc);
        let k = vm.intern("cos");         mt.raw_set(k, v_math_cos, &mut vm.gc);
        let k = vm.intern("tan");         mt.raw_set(k, v_math_tan, &mut vm.gc);
        let k = vm.intern("exp");         mt.raw_set(k, v_math_exp, &mut vm.gc);
        let k = vm.intern("log");         mt.raw_set(k, v_math_log, &mut vm.gc);
        let k = vm.intern("modf");        mt.raw_set(k, v_math_modf, &mut vm.gc);
        let k = vm.intern("type");        mt.raw_set(k, v_math_type, &mut vm.gc);
        let k = vm.intern("tointeger");   mt.raw_set(k, v_math_tointeger, &mut vm.gc);
        let k = vm.intern("random");      mt.raw_set(k, v_math_random, &mut vm.gc);
        let k = vm.intern("randomseed");  mt.raw_set(k, v_math_randomseed, &mut vm.gc);
        let k = vm.intern("fmod");        mt.raw_set(k, v_math_fmod, &mut vm.gc);
        let k = vm.intern("ult");         mt.raw_set(k, v_math_ult, &mut vm.gc);
    }
    let k_math = vm.intern("math");
    vm.globals.raw_set(k_math, Value::table(math_table_ptr), &mut vm.gc);
}

fn splitmix64(x: u64) -> u64 {
    let x = x.wrapping_add(0x9e3779b97f4a7c15);
    let x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    let x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}
