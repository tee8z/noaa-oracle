#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        if let Ok(cli) = toml::from_str::<daemon::Cli>(text) {
            let _ = cli.configuration();
        }
        if let Ok(cli) = toml::from_str::<oracle::Cli>(text) {
            let _ = cli.configuration();
        }
    }
});
