#![no_main]

libfuzzer_sys::fuzz_target!(|bytes: &[u8]| holdall_simulator::message_to_server(bytes));
