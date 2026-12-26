//! R9.3: `atomic_int` value type — ordering, CAS, exchange, and multi-task contention
//! across both script engines (tree + VM).

use std::path::PathBuf;
use std::process::Command;

fn bin() -> PathBuf {
    for key in ["CARGO_BIN_EXE_spid3r", "CARGO_BIN_EXE_spidr"] {
        if let Ok(p) = std::env::var(key) {
            let p = PathBuf::from(p);
            if p.is_file() {
                return p;
            }
        }
    }
    let exe = std::env::current_exe().expect("test executable path");
    let profile_dir = exe
        .parent()
        .and_then(|deps| deps.parent())
        .expect("profile directory");
    for stem in ["spid3r", "spidr"] {
        let cand = profile_dir.join(format!("{}{}", stem, std::env::consts::EXE_SUFFIX));
        if cand.is_file() {
            return cand;
        }
    }
    panic!("spid3r binary not found next to {}", profile_dir.display());
}

fn assert_both(name: &str, src: &str, expected: &str) {
    let dir = std::env::temp_dir().join(format!("spid3r_atomics_{}_{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let file = dir.join("app.matrix");
    std::fs::write(&file, src).expect("write");

    for engine in ["tree", "vm"] {
        let o = Command::new(bin())
            .args(["run", "--engine", engine, file.to_str().unwrap()])
            .output()
            .expect("spawn spid3r");
        assert_eq!(
            o.status.code(),
            Some(0),
            "[{engine}] stderr: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&o.stdout).replace("\r\n", "\n"),
            expected,
            "[{engine}] stdout mismatch"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn atomic_int_basic_load_store_exchange_cas() {
    let src = r#"
fn main() {
    let a = atomic_int(10);
    println(type_of(a));
    println(a.load());
    a.store(25);
    println(a.load());
    println(a.exchange(40));
    println(a.load());
    println(a.cas(99, 100));
    println(a.load());
    println(a.cas(40, 100));
    println(a.load());
    println(a.fetch_add(5));
    println(a.fetch_sub(3));
    println(a.load());
    let b = atomic_int();
    println(b.load());
    return 0;
}
"#;
    assert_both(
        "basic",
        src,
        "atomic_int\n10\n25\n25\n40\nfalse\n40\ntrue\n100\n100\n105\n102\n0\n",
    );
}

#[test]
fn atomic_int_spawn_contention_and_cas_loop() {
    let src = r#"
fn worker(counter, iters) {
    let i = 0;
    while i < iters {
        let cur = counter.load();
        if counter.cas(cur, cur + 1) {
            i = i + 1;
        }
    }
    return 0;
}

async fn main() {
    let counter = atomic_int(0);
    let fast = atomic_int(0);
    let t1 = spawn (() => { worker(counter, 150); fast.fetch_add(150); });
    let t2 = spawn (() => { worker(counter, 150); fast.fetch_add(150); });
    let t3 = spawn (() => { worker(counter, 150); fast.fetch_add(150); });
    let t4 = spawn (() => { worker(counter, 150); fast.fetch_add(150); });
    await t1;
    await t2;
    await t3;
    await t4;
    println(counter.load());
    println(fast.load());
    return 0;
}
"#;
    assert_both("contention", src, "600\n600\n");
}

fn assert_three_engines(name: &str, src: &str, expected: &str) {
    let dir = std::env::temp_dir().join(format!("spid3r_phase3_{}_{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let file = dir.join("app.matrix");
    std::fs::write(&file, src).expect("write");

    for engine in ["tree", "vm"] {
        let o = Command::new(bin())
            .args(["run", "--engine", engine, file.to_str().unwrap()])
            .output()
            .expect("spawn spid3r");
        assert_eq!(
            o.status.code(),
            Some(0),
            "[{engine}] stderr: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&o.stdout).replace("\r\n", "\n"),
            expected,
            "[{engine}] stdout mismatch"
        );
    }

    #[cfg(feature = "native")]
    {
        let exe = dir.join(if cfg!(windows) { "app.exe" } else { "app" });
        let build = Command::new(bin())
            .args(["build", file.to_str().unwrap(), "-o", exe.to_str().unwrap()])
            .output()
            .expect("build aot");
        assert_eq!(
            build.status.code(),
            Some(0),
            "[aot build] stderr: {}",
            String::from_utf8_lossy(&build.stderr)
        );
        let run = Command::new(&exe).output().expect("run aot");
        assert_eq!(
            run.status.code(),
            Some(0),
            "[aot run] stderr: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&run.stdout).replace("\r\n", "\n"),
            expected,
            "[aot] stdout mismatch"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn phase3_rwlock_stress_and_exception_safety_three_engines() {
    let src = r#"
fn main() {
    let rw = rwlock(map("a", 0, "b", 0));
    assert_eq(type_of(rw), "rwlock");

    // 1. Concurrent readers MUST NOT block each other (barrier would deadlock on a mutex).
    let in_readers = atomic_int(0);
    let reader_fn = fn() {
        let _v = rw.read_lock();
        in_readers.fetch_add(1);
        let spins = 0;
        while in_readers.load() < 4 && spins < 500000 {
            sleep_ms(1);
            spins = spins + 1;
        }
        let saw = in_readers.load();
        rw.read_unlock();
        return saw;
    };
    let r0 = spawn(reader_fn);
    let r1 = spawn(reader_fn);
    let r2 = spawn(reader_fn);
    let r3 = spawn(reader_fn);
    assert_eq(r0.join(), 4);
    assert_eq(r1.join(), 4);
    assert_eq(r2.join(), 4);
    assert_eq(r3.join(), 4);

    // 2. try_read_lock / try_write_lock semantics.
    assert(rw.try_read_lock());
    assert(not rw.try_write_lock());
    rw.read_unlock();
    assert(rw.try_write_lock());
    assert(not rw.try_read_lock());
    assert(not rw.try_write_lock());
    rw.write_unlock();

    // 3. Self-deadlock checks fail closed with catchable errors.
    let _rv = rw.read_lock();
    try { let _ = rw.write_lock(); return 1; } catch (e) { assert(string(e).contains("deadlock")); }
    rw.read_unlock();

    let _wv = rw.write_lock();
    try { let _ = rw.write_lock(); return 2; } catch (e) { assert(string(e).contains("deadlock")); }
    try { let _ = rw.read_lock(); return 3; } catch (e) { assert(string(e).contains("deadlock")); }
    rw.write_unlock();

    // 4. Nested read_lock / read_unlock preserves outer guard cleanly.
    let _r_out = rw.read_lock();
    let _r_in = rw.read_lock();
    rw.read_unlock();
    assert(not rw.try_write_lock());
    rw.read_unlock();
    assert(rw.try_write_lock());
    rw.write_unlock();

    // 5. with_read / with_write (0-arg & 1-arg) release lock even on thrown exception.
    try {
        rw.with_read(fn(m) {
            assert_eq(m["a"], 0);
            throw "boom_r";
        });
        return 4;
    } catch (e) {
        assert_eq(e, "boom_r");
    }
    assert(rw.try_write_lock());
    rw.write_unlock();

    try {
        rw.with_write(fn() {
            throw "boom_w";
        });
        return 5;
    } catch (e) {
        assert_eq(e, "boom_w");
    }
    assert(rw.try_read_lock());
    rw.read_unlock();

    // 6. get/set helpers + multi-writer/reader invariant stress.
    rw.set(map("a", 0, "b", 0));
    let w_fn = fn(iters: int) {
        let i = 0;
        while i < iters {
            let st = rw.write_lock();
            st["a"] = st["a"] + 1;
            st["b"] = st["b"] + 1;
            rw.write_unlock();
            i = i + 1;
        }
        return 0;
    };
    let s_fn = fn(iters: int) {
        let i = 0;
        while i < iters {
            let st = rw.read_lock();
            assert_eq(st["a"], st["b"]);
            rw.read_unlock();
            i = i + 1;
        }
        return 0;
    };
    let w1 = spawn(fn() { return w_fn(200); });
    let w2 = spawn(fn() { return w_fn(200); });
    let s1 = spawn(fn() { return s_fn(200); });
    let s2 = spawn(fn() { return s_fn(200); });
    assert_eq(w1.join(), 0);
    assert_eq(w2.join(), 0);
    assert_eq(s1.join(), 0);
    assert_eq(s2.join(), 0);

    let final_st = rw.get();
    assert_eq(final_st["a"], 400);
    assert_eq(final_st["b"], 400);

    println("PHASE3_RWLOCK_OK");
    return 0;
}
"#;
    assert_three_engines("rwlock", src, "PHASE3_RWLOCK_OK\n");
}

#[test]
fn phase3_atomic_int_cas_bitwise_and_aot_shard_scaling() {
    let src = r#"
fn main() {
    // 1. atomic_int fetch_or / fetch_and basic semantics
    let flags = atomic_int(0);
    assert_eq(flags.fetch_or(1), 0);
    assert_eq(flags.fetch_or(4), 1);
    assert_eq(flags.load(), 5);
    assert_eq(flags.fetch_and(1), 5);
    assert_eq(flags.load(), 1);

    // 2. 8-worker CAS sequence + fetch_or bitmask stress
    let seq = atomic_int(0);
    let mask = atomic_int(0);
    let workers = [];
    let w = 0;
    while w < 8 {
        let bit = shl(1, w);
        workers.push(spawn(fn() {
            mask.fetch_or(bit);
            let k = 0;
            while k < 50 {
                let cur = seq.load();
                if seq.cas(cur, cur + 1) {
                    k = k + 1;
                }
            }
            return 1;
        }));
        w = w + 1;
    }
    let j = 0;
    while j < 8 {
        assert_eq(workers[j].join(), 1);
        j = j + 1;
    }
    assert_eq(seq.load(), 400);
    assert_eq(mask.load(), 255);
    assert_eq(mask.fetch_and(0xf0), 255);
    assert_eq(mask.load(), 0xf0);

    // 3. Shared-nothing shard scaling with unboxed iobuf LE reads/writes
    let n_shards = os_cpu_count();
    if n_shards > 16 { n_shards = 16; }
    if n_shards < 1 { n_shards = 1; }
    let shards = [];
    let s = 0;
    while s < n_shards {
        let sid = s;
        shards.push(spawn(fn() {
            let ib = iobuf(64);
            let acc = 0;
            let i = 0;
            while i < 2000 {
                let v = i + sid * 1000;
                ib.write_i64_le(0, v);
                ib.write_u32_le(8, v & 65535);
                let x = ib.read_i64_le(0);
                let y = ib.read_u32_le(8);
                acc = acc + x + y;
                i = i + 1;
            }
            return acc;
        }));
        s = s + 1;
    }
    let s2 = 0;
    while s2 < n_shards {
        let expected_sum = 0;
        let k = 0;
        while k < 2000 {
            let v = k + s2 * 1000;
            expected_sum = expected_sum + v + (v & 65535);
            k = k + 1;
        }
        assert_eq(shards[s2].join(), expected_sum);
        s2 = s2 + 1;
    }

    // 4. Bounds & u32 range checks on unboxed AOT iobuf intrinsics
    let chk = iobuf(16);
    chk.write_i64_le(0, -1234567890123);
    chk.write_u32_le(8, 0xdeadbeef);
    assert_eq(chk.read_i64_le(0), -1234567890123);
    assert_eq(chk.read_u32_le(8), 0xdeadbeef);
    try { let _ = chk.read_i64_le(12); return 10; } catch (e) {}
    try { chk.write_u32_le(8, -1); return 11; } catch (e) {}
    try { chk.write_u32_le(8, 4294967296); return 12; } catch (e) {}
    try { chk.write_i64_le(12, 1); return 13; } catch (e) {}

    println("PHASE3_ATOMICS_SHARDS_OK");
    return 0;
}
"#;
    assert_three_engines("atomics_shards", src, "PHASE3_ATOMICS_SHARDS_OK\n");
}
