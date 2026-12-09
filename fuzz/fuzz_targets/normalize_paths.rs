#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        if let Some(norm) = ahi_policy::normalize_relative_path(text) {
            assert_eq!(ahi_policy::normalize_relative_path(&norm), Some(norm));
        }
        if let Some(host) = ahi_policy::normalize_host_path(text) {
            assert_eq!(ahi_policy::normalize_host_path(&host), Some(host));
        }
        let _ = ahi_policy::valid_rule_id(text);
    }
});
