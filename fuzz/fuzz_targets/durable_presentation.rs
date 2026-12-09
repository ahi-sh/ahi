#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = serde_json::from_slice::<ahi_durable::ToolPresentation>(data);
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = ahi_agent::parse_selection(text);
        let _ = ahi_agent::Protocol::parse(text);
        let _ = ahi_agent::ThinkingLevel::parse(text);
    }
});
