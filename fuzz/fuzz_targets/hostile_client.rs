#![no_main]

libfuzzer_sys::fuzz_target!(|bytes: &[u8]| holdall_simulator::hostile_client(holdall_simulator::Rng::from_bytes(
    bytes
)));
