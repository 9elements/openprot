// Licensed under the Apache-2.0 license
// SPDX-License-Identifier: Apache-2.0

//! The Device side of the OCP Recovery interface, which the eRoT plays
//! while a Recovery Agent recovers it.
//!
//! The crate follows OCP Secure Firmware Recovery, version 1.2. It holds
//! the register values the Recovery Agent addresses ([`RecoveryInterface`]),
//! the staging memory that receives the pushed image ([`FifoSink`],
//! [`RamStaging`]) and the function that serves 1 access of the Recovery
//! Agent ([`dispatch`]). The crate does no bus I/O, so the host tests run it
//! without hardware, and a transport server calls `dispatch` for each
//! access it receives.
//!
//! The recovery flow reports the device state and the recovery status
//! through the setters of [`RecoveryInterface`], and reads the commands of
//! the Recovery Agent with [`RecoveryInterface::take_activation`] and
//! [`RecoveryInterface::take_reset_request`].

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented
)]
// A test unwraps the result of a call it set up, so a panic marks a test bug.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod dispatch;
mod registers;
mod staging;

pub use dispatch::dispatch;
pub use registers::{ActivationRequest, RecoveryInterface};
pub use staging::{FifoSink, RamStaging, StagingError};
