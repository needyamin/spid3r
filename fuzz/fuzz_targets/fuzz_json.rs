#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        if let Ok(val) = spid3r_lang::stdlib::json_parse_str(text) {
            let _ = spid3r_lang::stdlib::json_write_arc(&val);
        }
    }
});
