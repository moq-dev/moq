#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| kixel_net::fuzz::kixel_tunnels(data));
