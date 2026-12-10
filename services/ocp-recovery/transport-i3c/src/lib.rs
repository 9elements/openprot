// Licensed under the Apache-2.0 license
// SPDX-License-Identifier: Apache-2.0

//! The I3C framing of the OCP Recovery interface on the Device side.
//!
//! The crate follows OCP Recovery 1.2, section 8.4. [`serve_private_write`]
//! takes 1 private write that the I3C target received, checks the frame
//! length, the length field and the PEC, and calls
//! `openprot_ocp_recovery_server::dispatch` for the access the frame holds.
//! For a read select, `serve_private_write` also stages the frame that the
//! next private read returns. The process that owns the I3C target runs the
//! loop, takes the interrupt and drains the private writes from the target,
//! and calls `serve_private_write` once for each private write.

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

mod address;
mod bus;
mod frame;

use core::marker::PhantomData;
use core::mem::size_of;
#[cfg(doc)]
use openprot_ocp_recovery_api::ProtocolError;

use openprot_ocp_recovery_api::Transport;
use openprot_ocp_recovery_server::{dispatch, FifoSink, RecoveryInterface};
use util_pec::Pec;

pub use address::TargetAddress;
pub use bus::{I3cTargetBus, MIN_MAX_WRITE_LENGTH};
pub use frame::{
    ReadResponseHeader, ReadSelectHeader, WriteHeader, MAX_READ_RESPONSE_FRAME, PEC_SIZE,
};

use frame::{Access, Frame, ReadResponse};

/// What [`serve_private_write`] did with a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameOutcome {
    /// The frame was a write with a matching PEC and length field, and
    /// `serve_private_write` called `dispatch` with the payload. `dispatch`
    /// may still refuse the write and set the protocol error for the
    /// Recovery Agent to read from `DEVICE_STATUS`.
    WritePassedToDispatch,
    /// The frame was a read select, and `serve_private_write` staged the
    /// response frame of `payload_len` payload bytes for the next private
    /// read.
    ReadStaged {
        /// The number of payload bytes in the staged frame, without the length
        /// field and the PEC.
        payload_len: usize,
    },
    /// The frame was a read select and `dispatch` refused the read and set the
    /// protocol error, so `serve_private_write` staged no response and the next
    /// private read gets a NACK.
    ReadRefused,
    /// `serve_private_write` discarded the frame, did not call `dispatch` and
    /// set the protocol error that the cause names.
    Discarded(DiscardCause),
}

/// Why [`serve_private_write`] discarded a frame, and the protocol error it
/// set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscardCause {
    /// The frame has 0, 1 or 3 bytes, so the frame is neither a read select (a
    /// command code and a PEC) nor a write (a whole header and a PEC).
    /// `serve_private_write` set [`ProtocolError::LengthWriteError`].
    FrameLength,
    /// The length field differs from the number of payload bytes that
    /// arrived. `serve_private_write` set
    /// [`ProtocolError::LengthWriteError`].
    LengthFieldMismatch,
    /// The PEC differs from the PEC that the address byte and the frame give.
    /// `serve_private_write` set [`ProtocolError::CrcError`].
    PecMismatch,
}

/// Serves 1 private write of the Recovery Agent.
///
/// `frame` holds the bytes of the private write without the address byte, PEC
/// included. `address` is the 7-bit address the write arrived on, and `pec`
/// computes the CRC-8 that the PEC holds. The PEC of a private write covers the
/// address byte and every frame byte before the PEC. The PEC of a response
/// covers the address byte of the private read, the length field and the
/// payload, and does not cover the read select.
///
/// `serve_private_write` first discards the response that an earlier read
/// select staged and the Recovery Agent did not read, so a private read
/// returns only the response to the latest read select. Then
/// `serve_private_write` checks the frame length, the length field of a write
/// and the PEC, in this order. For a frame with a wrong frame length, length
/// field or PEC, `serve_private_write` sets the protocol error and does not
/// call `dispatch`. A write with a correct frame length, length field and PEC
/// goes to `dispatch` with the payload. A read select goes to `dispatch` with
/// no payload, and `serve_private_write` stages the length field, the payload
/// and the PEC for a non-empty response.
///
/// The check order follows the i3c-core receiver
/// (`src/recovery/recovery_receiver.sv`), which sets the length write error for
/// a frame that ends before the declared payload and the PEC have arrived or
/// has more bytes than declared, and compares the PEC only for a frame with the
/// declared number of bytes.
/// `serve_private_write` does not call `dispatch` for a frame with a wrong PEC,
/// and `dispatch` checks the register size against the payload length, so a
/// frame with a wrong PEC and a wrong register size gets the CRC error, as in
/// the i3c-core receiver. OCP Recovery 1.2 says that the Device should discard
/// a write with a wrong PEC, and `serve_private_write` discards a frame with a
/// wrong frame length or a wrong length field in the same way.
///
/// A frame of 0, 1 or 3 bytes is no read select and no write with a whole
/// header and a PEC, so `serve_private_write` sets the length write error for
/// it. The caller passes a frame with no mark for a stop or a repeated start,
/// so `serve_private_write` takes a frame of 2 bytes as a read select in both
/// cases. The i3c-core receiver takes the 2 bytes as a read select only before
/// a repeated start, and sets the length write error after a stop.
///
/// When `dispatch` serves a read select of `DEVICE_STATUS`, the staged frame
/// holds the protocol error that `dispatch` or `serve_private_write` set
/// earlier and the Recovery Agent has not read yet. Then `dispatch` clears the
/// protocol error byte before the Recovery Agent reads the staged frame. After
/// a bus error from the staging, the protocol error byte stays cleared. OCP
/// Recovery 1.2 does not say when the Device clears the protocol error byte for
/// a read in 2 transfers.
///
/// # Errors
///
/// Returns the [`I3cTargetBus::Error`] of the first bus call that fails. After
/// a failed discard, `serve_private_write` served no part of the frame and
/// set no protocol error, so the caller can pass the same frame again. After a
/// failed staging, `dispatch` already served the read select, and the next
/// private read gets a NACK.
pub fn serve_private_write<S, B, P>(
    iface: &mut RecoveryInterface,
    sink: &mut S,
    bus: &mut B,
    pec: &P,
    address: TargetAddress,
    frame: &[u8],
) -> Result<FrameOutcome, B::Error>
where
    S: FifoSink,
    B: I3cTargetBus,
    P: Pec,
{
    bus.discard_staged_private_read()?;

    let Some(frame) = Frame::parse(frame) else {
        iface.set_length_write_error();
        return Ok(FrameOutcome::Discarded(DiscardCause::FrameLength));
    };
    // The i3c-core receiver counts the payload bytes against the length field
    // while the bytes arrive, so a mismatch comes before the PEC comparison.
    if let Access::Write {
        declared_length,
        payload,
        ..
    } = frame.access()
        && declared_length != payload.len()
    {
        iface.set_length_write_error();
        return Ok(FrameOutcome::Discarded(DiscardCause::LengthFieldMismatch));
    }
    if frame_pec(pec, address.write_byte(), frame.covered()) != frame.received_pec() {
        iface.set_crc_error();
        return Ok(FrameOutcome::Discarded(DiscardCause::PecMismatch));
    }

    let transport = Transport::Negotiated(WritePayloadLimit::<B>::VALUE);
    match frame.access() {
        Access::Write {
            command, payload, ..
        } => {
            // A write has no response, so `resp` is empty.
            dispatch(iface, sink, command, Some(payload), &mut [], transport);
            Ok(FrameOutcome::WritePassedToDispatch)
        }
        Access::ReadSelect { command } => {
            let mut response = ReadResponse::new();
            let payload_len = dispatch(
                iface,
                sink,
                command,
                None,
                response.payload_mut(),
                transport,
            );
            let read_byte = address.read_byte();
            // `dispatch` returns 0 for a refused read, and never more than
            // `resp.len()`. `seal` still refuses a length above the buffer.
            let sealed = if payload_len == 0 {
                None
            } else {
                response.seal(payload_len, |covered| frame_pec(pec, read_byte, covered))
            };
            match sealed {
                Some(response_frame) => {
                    bus.stage_private_read(response_frame)?;
                    Ok(FrameOutcome::ReadStaged { payload_len })
                }
                None => Ok(FrameOutcome::ReadRefused),
            }
        }
    }
}

// The minimum leaves room for a payload byte, so the subtraction in
// `WritePayloadLimit::VALUE` cannot underflow.
const _: () = assert!(MIN_MAX_WRITE_LENGTH > size_of::<WriteHeader>() + PEC_SIZE);

/// The payload limit that `serve_private_write` derives from
/// [`I3cTargetBus::MAX_WRITE_LENGTH`] by taking off the command code, the
/// length field and the PEC. The [`MIN_MAX_WRITE_LENGTH`] doc says which values
/// the build refuses.
struct WritePayloadLimit<B>(PhantomData<B>);

impl<B: I3cTargetBus> WritePayloadLimit<B> {
    const VALUE: usize = {
        let framing = size_of::<WriteHeader>() + PEC_SIZE;
        assert!(B::MAX_WRITE_LENGTH >= MIN_MAX_WRITE_LENGTH);
        B::MAX_WRITE_LENGTH - framing
    };
}

/// The running CRC before the first byte, as the `Pec::update` doc gives it.
const PEC_INIT: u8 = 0;

/// The PEC of a transfer: the address byte first, then the frame bytes.
fn frame_pec<P: Pec>(pec: &P, address_byte: u8, covered: &[u8]) -> u8 {
    pec.update(pec.update(PEC_INIT, &[address_byte]), covered)
}

#[cfg(test)]
mod tests;
