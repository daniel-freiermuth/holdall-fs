#![no_main]

libfuzzer_sys::fuzz_target!(|bytes: &[u8]| holdall_simulator::hostile_server(holdall_simulator::Rng::from_bytes(
    bytes
)));
