// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg_attr(windows, windows_subsystem = "windows")]
fn main() -> std::process::ExitCode {
    #[cfg(windows)]
    match atk_pulse_replay::overview::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("atk-pulse-overview: {error}");
            atk_pulse_replay::overview::show_error(&error.to_string());
            std::process::ExitCode::FAILURE
        }
    }
    #[cfg(not(windows))]
    std::process::ExitCode::FAILURE
}
