// SPDX-License-Identifier: GPL-3.0-or-later
fn main() -> std::process::ExitCode {
    #[cfg(windows)]
    if let Err(error) = atk_pulse_replay::live::run() {
        eprintln!("atk-pulse-hid: {error}");
        return std::process::ExitCode::FAILURE;
    } else {
        return std::process::ExitCode::SUCCESS;
    }
    #[cfg(not(windows))]
    {
        eprintln!("atk-pulse-hid requires Windows.");
        std::process::ExitCode::FAILURE
    }
}
