#![no_main]

libfuzzer_sys::fuzz_target!(|bytes: &[u8]| holdall_simulator::answer_to_client(bytes));
