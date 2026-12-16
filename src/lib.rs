// SPDX-License-Identifier: GPL-3.0-or-later
#![deny(unsafe_op_in_unsafe_fn)]
pub mod estimate;
pub mod input;
#[cfg(windows)]
pub mod live;
pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[cfg(windows)]
pub mod overview;

#[cfg(windows)]
mod trend;

#[cfg(windows)]
mod storage;

#[cfg(windows)]
mod export;
