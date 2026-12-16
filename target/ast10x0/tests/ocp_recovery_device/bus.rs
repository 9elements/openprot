// Licensed under the Apache-2.0 license
// SPDX-License-Identifier: Apache-2.0

//! [`TargetBus`], the [`I3cTargetBus`] over the AST1060 I3C target driver.

use ast10x0_peripherals::i3c::{take_target_read_done, I3cController, I3cError, Ready};
use openprot_ocp_recovery_transport_i3c::I3cTargetBus;

use crate::{config, I3cHw};

/// Stages response frames in the transmit queue of the I3C target.
///
/// The driver has no register that says whether a staged frame is still in
/// the transmit queue, so `TargetBus` records each staged frame and clears
/// the record when the interrupt service reports the read.
pub struct TargetBus<'ctrl, 'c> {
    ctrl: &'ctrl mut I3cController<'c, I3cHw, Ready>,
    /// `stage_private_read` sets the flag. A read of the frame or a discard
    /// clears the flag.
    staged: bool,
    /// The number of `target_cancel_response` calls that returned `Ok`, for
    /// the bench log. The count wraps at `u32::MAX`.
    cancels: u32,
}

impl<'ctrl, 'c> TargetBus<'ctrl, 'c> {
    /// Wraps `ctrl` with no frame staged, because the serving loop stages
    /// the first frame after `TargetBus::new`.
    pub fn new(ctrl: &'ctrl mut I3cController<'c, I3cHw, Ready>) -> Self {
        Self {
            ctrl,
            staged: false,
            cancels: 0,
        }
    }

    /// The count of `target_cancel_response` calls that returned `Ok`, which
    /// the serving loop copies into `BenchCounts` for the bench log.
    pub fn cancels(&self) -> u32 {
        self.cancels
    }

    /// The I3C controller the bus stages through, for the calls of the
    /// serving loop between frames.
    pub fn controller(&mut self) -> &mut I3cController<'c, I3cHw, Ready> {
        self.ctrl
    }

    /// Takes the latch of the interrupt service that says the controller
    /// read a staged frame.
    fn take_read_done(&self) -> bool {
        take_target_read_done(usize::from(self.ctrl.bus_num()))
    }
}

impl I3cTargetBus for TargetBus<'_, '_> {
    type Error = I3cError;

    const MAX_WRITE_LENGTH: usize = config::MAX_WRITE_LENGTH;

    fn stage_private_read(&mut self, frame: &[u8]) -> Result<(), I3cError> {
        // `target_cancel_response` runs the interrupt service, which can set
        // the latch for a read of the earlier frame. Clear the latch here, or
        // the next discard reads the stale latch as a read of this frame and
        // keeps this frame in the transmit queue.
        let _ = self.take_read_done();
        self.ctrl.target_stage_read(frame)?;
        self.staged = true;
        Ok(())
    }

    fn discard_staged_private_read(&mut self) -> Result<(), I3cError> {
        if self.take_read_done() {
            self.staged = false;
        }
        if self.staged {
            // `target_cancel_response` disables the target while the queues
            // reset, so the discard runs the reset only for a frame the
            // controller did not read.
            self.ctrl.target_cancel_response()?;
            self.staged = false;
            self.cancels = self.cancels.wrapping_add(1);
        }
        Ok(())
    }

    fn has_unread_private_read(&mut self) -> bool {
        // The interrupt service sets no latch for a response with an error
        // status, so a frame whose private read ended with an error stays
        // recorded as unread, and a repeated read select keeps the frame.
        if self.staged && self.take_read_done() {
            self.staged = false;
        }
        self.staged
    }
}
