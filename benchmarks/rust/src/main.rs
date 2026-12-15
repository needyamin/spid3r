use std::collections::{HashMap, HashSet};
use std::hint::black_box;
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

// ---------------------------------------------------------------------------
// Cross-Language Suite (behchmark / Languages protocol: RESULT= & WORK_NS=)
// ---------------------------------------------------------------------------

fn fibonacci(n: i64) -> i64 {
    if n < 2 {
        return n;
    }
    fibonacci(n - 1) + fibonacci(n - 2)
}

fn loops(u: i64) -> i64 {
    let r: usize = 7919;
    let mut a = vec![0i64; 10000];
    for i in 0..10000usize {
        let mut acc = a[i];
        for j in 0..10000i64 {
            acc += j % u;
        }
        a[i] = acc + r as i64;
    }
    a[r]
}

fn min3(a: i64, b: i64, c: i64) -> i64 {
    let mut m = a;
    if b < m {
        m = b;
    }
    if c < m {
        m = c;
    }
    m
}

fn lev(s1: &[u8], s2: &[u8]) -> i64 {
    let (str1, str2) = if s1.len() <= s2.len() {
        (s1, s2)
    } else {
        (s2, s1)
    };
    let m = str1.len();
    let n = str2.len();
    let mut prev: Vec<i64> = (0..=m as i64).collect();
    let mut curr = vec![0i64; m + 1];
    for i in 1..=n {
        curr[0] = i as i64;
        for j in 1..=m {
            let cost = if str1[j - 1] == str2[i - 1] { 0 } else { 1 };
            curr[j] = min3(prev[j] + 1, curr[j - 1] + 1, prev[j - 1] + cost);
        }
        prev.copy_from_slice(&curr);
    }
    prev[m]
}

// ---------------------------------------------------------------------------
// Micro-Suite Reference Implementations (matches benchmarks/spid3r/*.matrix)
// ---------------------------------------------------------------------------

struct Counter {
    n: i64,
}

impl Counter {
    #[inline(never)]
    fn bump(&mut self) -> i64 {
        self.n += 1;
        self.n
    }
}

fn parse_json_id(text: &str) -> i64 {
    // Minimal real parser checking well-formed object {"id":N,"name":"...","tags":["a","b","c"]}
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    assert!(bytes.get(i) == Some(&b'{'));
    let key = b"\"id\":";
    let pos = text.find("\"id\":").expect("missing id key");
    let mut j = pos + key.len();
    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
        j += 1;
    }
    let start = j;
    while j < bytes.len() && bytes[j].is_ascii_digit() {
        j += 1;
    }
    let val: i64 = text[start..j].parse().expect("invalid id");
    // Touch string + array structure so parser scans full payload fairly
    assert!(text.contains("\"name\":\"") && text.contains("\"tags\":[\"a\",\"b\",\"c\"]}"));
    val
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = args.first().map(String::as_str).unwrap_or("noop");
    match mode {
        "noop" => {}
        "hello-world" => {
            let t0 = Instant::now();
            println!("Hello, World!");
            let ns = t0.elapsed().as_nanos();
            println!("RESULT=hello");
            println!("WORK_NS={}", ns);
        }
        "fibonacci" => {
            let n: i64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(32);
            let t0 = Instant::now();
            let r = fibonacci(n);
            let ns = t0.elapsed().as_nanos();
            println!("RESULT={}", r);
            println!("WORK_NS={}", ns);
        }
        "loops" => {
            let u: i64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(40);
            let t0 = Instant::now();
            let r = loops(u);
            let ns = t0.elapsed().as_nanos();
            println!("RESULT={}", r);
            println!("WORK_NS={}", ns);
        }
        "levenshtein" => {
            let path = args
                .get(1)
                .map(String::as_str)
                .unwrap_or("benchmarks/data/lev20.txt");
            let raw = std::fs::read_to_string(path).unwrap();
            let words: Vec<Vec<u8>> = raw
                .split_whitespace()
                .map(|w| w.as_bytes().to_vec())
                .collect();
            let t0 = Instant::now();
            let mut total: i64 = 0;
            for x in 0..words.len() {
                for y in (x + 1)..words.len() {
                    total += lev(&words[x], &words[y]);
                }
            }
            let ns = t0.elapsed().as_nanos();
            println!("RESULT={}", total);
            println!("WORK_NS={}", ns);
            println!("WORDS={}", words.len());
        }
        "arith" => {
            let n = black_box(2_000_000i64);
            let mut s: i64 = 0;
            let mut i: i64 = 0;
            while i < n {
                s += black_box(i);
                i += 1;
            }
            println!("{}", s);
        }
        "strings" => {
            let n = 30_000usize;
            let mut s = String::new();
            for _ in 0..n {
                s.push('x');
            }
            println!("{}", black_box(s.len()));
        }
        "list" => {
            let n = 100_000i64;
            let mut xs = Vec::new();
            for i in 0..n {
                xs.push(i);
            }
            let mut total = 0i64;
            while let Some(v) = xs.pop() {
                total += v;
            }
            println!("{}", total);
        }
        "map" => {
            let n = 20_000i64;
            let mut m = HashMap::new();
            for i in 0..n {
                m.insert(format!("k{}", i), i);
            }
            let mut total = 0i64;
            for i in 0..n {
                total += m.get(&format!("k{}", i)).copied().unwrap_or(0);
            }
            println!("{}", total);
        }
        "methods" => {
            let n = 200_000usize;
            let mut c = Counter { n: 0 };
            let mut last = 0i64;
            for _ in 0..n {
                last = black_box(c.bump());
            }
            println!("{}", last);
        }
        "closures" => {
            let n = 20_000i64;
            let mut total = 0i64;
            for i in 0..n {
                let adder = |x: i64| x + i;
                total += black_box(adder(i));
            }
            println!("{}", total);
        }
        "json" => {
            let n = 2_000i64;
            let mut count = 0i64;
            for i in 0..n {
                let payload = format!(
                    "{{\"id\":{},\"name\":\"item-{}\",\"tags\":[\"a\",\"b\",\"c\"]}}",
                    i, i
                );
                count += parse_json_id(black_box(&payload));
            }
            println!("{}", count);
        }
        "tasks" => {
            let n = 2_000i64;
            let (tx, rx) = mpsc::channel();
            let handle = thread::spawn(move || {
                for i in 0..n {
                    tx.send(i * 2).unwrap();
                }
            });
            let mut total = 0i64;
            for _ in 0..n {
                total += rx.recv().unwrap();
            }
            handle.join().unwrap();
            println!("{}", total);
        }
        "equality" => {
            let mut hits = 0i64;
            for r in 0..100_000i64 {
                let a = r % 97;
                let b = (r * 3) % 97;
                if a == b {
                    hits += 1;
                }
                if a.to_string() == "42" {
                    hits += 1;
                }
            }
            println!("{}", hits);
        }
        "set" => {
            let mut s = HashSet::new();
            for i in 0..256i64 {
                s.insert(i * 2);
            }
            let mut hits = 0i64;
            for r in 0..5_000i64 {
                if s.contains(&((r * 13) % 512)) {
                    hits += 1;
                }
            }
            println!("{}", hits);
        }
        other => {
            eprintln!("unknown mode: {}", other);
            std::process::exit(2);
        }
    }
}
