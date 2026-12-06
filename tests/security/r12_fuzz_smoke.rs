//! R12.2: Smoke/property suite exercising all pure I/O, serialization, and tar
//! fuzz entry points on adversarial, truncated, and malformed byte
//! inputs (verifies zero panics and bounded failure).

use spid3r_lang::pkg::read_tar;
use spid3r_lang::stdlib::net::fuzz_parse_http_and_chunked;
use spid3r_lang::stdlib::serialize::fuzz_decode_all;

#[test]
fn r12_2_pure_fuzz_surfaces_never_panic_on_malformed_inputs() {
    let corpus: &[&[u8]] = &[
        b"",
        b"\x00",
        b"\xff\xff\xff\xff\xff\xff\xff\xff",
        b"5\r\nhello\r\n0\r\n\r\n",
        b"ffffffffffffffff\r\nbad",
        b"\x81\x85\x11\x22\x33\x44\x55\x66\x77\x88\x99",
        b"\x81\xfe\xff\xff",
        b"\x81\xff\x7f\xff\xff\xff\xff\xff\xff\xff",
        b"\x9f\xff\xdf\xff\xc1",
        b"{invalid json",
        b"ustar\x00../etc/passwd",
    ];
    for &sample in corpus {
        fuzz_parse_http_and_chunked(sample);
        fuzz_decode_all(sample);
        let _ = read_tar(sample);
    }

    // Deterministic pseudo-random byte sweep (256 cases, 0..128 bytes each)
    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
    for i in 0..256usize {
        let len = i % 128;
        let mut buf = Vec::with_capacity(len);
        for _ in 0..len {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            buf.push((seed >> 56) as u8);
        }
        fuzz_parse_http_and_chunked(&buf);
        fuzz_decode_all(&buf);
        let _ = read_tar(&buf);
    }
}

/// Phase 4 (`p4_5`): Deterministic adversarial & PRNG smoke fuzzing across all
/// 5 parser surfaces (lexer, parser, JSON, CBOR/MsgPack/PB, and regex) — zero
/// panics and bounded execution.
#[test]
fn plan1_p4_all_five_parser_surfaces_fuzz_smoke_panic_free() {
    let json_samples = [
        "",
        "null",
        "true",
        "false",
        "-0",
        "1e999999",
        "\"\\uD800\"",
        "\"\\uDC00\"",
        &"[".repeat(256),
        &"{\"a\":".repeat(256),
        "{\"a\":1,}",
        "[1,2,3,]",
        "\"unterminated\\",
        "{1:2}",
        "NaN",
        "Infinity",
    ];
    for s in json_samples {
        if let Ok(v) = spid3r_lang::stdlib::json_parse_str(s) {
            let _ = spid3r_lang::stdlib::json_write_arc(&v);
        }
    }

    let regex_pairs = [
        ("", ""),
        ("(", "abc"),
        ("[a-z", "abc"),
        ("((a+)+)+b", "aaaaaaaaaaaaaaaaaaaaaaaaaac"),
        ("a*a*a*a*a*b", "aaaaaaaaaaaaaaaaaaaaaac"),
        ("\\", "\\"),
        ("(?P<x>a)", "a"),
        ("a{99999999}", "aaa"),
        ("[z-a]", "m"),
        ("^$|.*+", "hello\nworld"),
    ];
    for (pat, text) in regex_pairs {
        let _ = spid3r_lang::stdlib::regex::regex_match(pat, text);
        let _ = spid3r_lang::stdlib::regex::regex_find(pat, text);
        let _ = spid3r_lang::stdlib::regex::regex_find_all(pat, text);
        let _ = spid3r_lang::stdlib::regex::regex_replace(pat, text, "X");
    }

    let mut seed: u64 = 0xD1B5_4A32_D192_ED03;
    let alphabet = b"(){}[]\"'\\0123456789abcXYZ+-*/?:.,; \t\r\n=<>!|&^~$#@";
    for i in 0..512usize {
        let len = (i % 96) + 1;
        let mut s = String::with_capacity(len);
        let mut raw = Vec::with_capacity(len);
        for _ in 0..len {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let b = (seed >> 56) as u8;
            raw.push(b);
            s.push(alphabet[(b as usize) % alphabet.len()] as char);
        }
        // 1 & 2. Lexer + Parser
        if let Ok(toks) =
            spid3r_lang::lexer::Lexer::new(&s, std::sync::Arc::from("<fuzz>")).tokenize()
        {
            let _ = spid3r_lang::parser::parse(toks);
        }
        // 3. JSON
        if let Ok(v) = spid3r_lang::stdlib::json_parse_str(&s) {
            let _ = spid3r_lang::stdlib::json_write_arc(&v);
        }
        // 4. CBOR / MsgPack / Protobuf
        fuzz_decode_all(&raw);
        // 5. Regex
        let mid = s.len() / 2;
        let (pat, txt) = s.split_at(mid);
        let _ = spid3r_lang::stdlib::regex::regex_match(pat, txt);
        let _ = spid3r_lang::stdlib::regex::regex_find(pat, txt);
    }
}
