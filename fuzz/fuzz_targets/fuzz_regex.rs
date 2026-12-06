#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Split fuzz bytes on the first NUL (or midpoint) into (pattern, text)
    // capped to keep individual libFuzzer iterations fast.
    if data.len() > 2048 {
        return;
    }
    let split = data
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(data.len() / 2);
    let (p_bytes, rest) = data.split_at(split);
    let t_bytes = rest.strip_prefix(&[0]).unwrap_or(rest);
    if let (Ok(pat), Ok(text)) = (std::str::from_utf8(p_bytes), std::str::from_utf8(t_bytes)) {
        let _ = spid3r_lang::stdlib::regex::regex_match(pat, text);
        let _ = spid3r_lang::stdlib::regex::regex_find(pat, text);
        let _ = spid3r_lang::stdlib::regex::regex_find_all(pat, text);
        let _ = spid3r_lang::stdlib::regex::regex_replace(pat, text, "X");
    }
});
