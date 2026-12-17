// Licensed under the Apache-2.0 license
// SPDX-License-Identifier: Apache-2.0

//! The decision functions of [`RecoverySequence`]: each function takes the
//! parsed register that the access of a phase read and returns the
//! [`Transition`] of the step. The functions make no register access, so a
//! test calls a decision function without a `RegisterAccess`.
//!
//! [`RecoverySequence`]: super::RecoverySequence

use openprot_ocp_recovery_api::regs::{
    DeviceStatus, ProtocolError, RecoveryImageActivation, ReportedState,
};

use super::{SequenceError, SequenceOutcome, SequenceWait};

/// The phase that a step sets after the register access, and the progress
/// that the step returns. `RecoverySequence::apply` turns a `Transition` into
/// the phase and the progress.
///
/// `Transition` names only phases without a push, so `Transition` derives
/// `Debug` and `PartialEq`, which `Phase` cannot derive: `FifoImagePush` in
/// `Phase::PushImage` borrows a `&dyn ByteSource` and derives neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Transition {
    /// Sets the phase to `ReadProtCapForPush` and returns `Continue`.
    ReadProtCapForPush,
    /// Sets the phase to `WaitForRecoveryStatus` and returns `Continue`.
    WaitForRecoveryStatus,
    /// Sets the phase to `ActivateReadRecoveryStatus` and returns `Continue`.
    ActivateReadRecoveryStatus,
    /// Keeps the phase and returns `Waiting`, so the next step repeats the
    /// read.
    Wait(SequenceWait),
    /// Ends the sequence with the outcome.
    Done(SequenceOutcome),
}

/// Decides the step after the `DEVICE_STATUS` read before the first
/// `RECOVERY_CTRL` write, from the state that `DEVICE_STATUS` reports.
pub(super) fn decide_device_status(state: ReportedState) -> Transition {
    use ReportedState as S;
    match state {
        S::DeviceHealthy | S::RunningRecoveryImage => {
            Transition::Done(SequenceOutcome::DeviceHealthy)
        }
        S::RecoveryMode(_) => Transition::ReadProtCapForPush,
        state @ (S::BootFailure(_) | S::FatalError) => {
            Transition::Done(SequenceOutcome::DeviceFailed { state })
        }
        state @ (S::StatusPending | S::DeviceError | S::RecoveryPending(_)) => {
            Transition::Wait(SequenceWait::ReadDeviceStatus(state))
        }
    }
}

/// Decides the step after the `DEVICE_STATUS` read that follows a
/// `RECOVERY_CTRL` write with `activation`.
///
/// `decide_recovery_ctrl` returns [`SequenceError::Protocol`] when `status`
/// reports a protocol error. The caller ends the sequence with the error.
pub(super) fn decide_recovery_ctrl<E>(
    activation: RecoveryImageActivation,
    status: &DeviceStatus,
) -> Result<Transition, SequenceError<E>> {
    let error = status.protocol_error();
    if error != ProtocolError::NoProtocolError {
        return Err(SequenceError::Protocol { activation, error });
    }
    use ReportedState as S;
    Ok(match status.reported() {
        state @ (S::BootFailure(_) | S::FatalError) => {
            Transition::Done(SequenceOutcome::DeviceFailed { state })
        }
        // Only the write before the first push carries
        // `DoNotActivateRecoveryImage`, so the Recovery Agent has pushed no
        // image yet.
        S::DeviceHealthy | S::RunningRecoveryImage
            if activation == RecoveryImageActivation::DoNotActivateRecoveryImage =>
        {
            Transition::Done(SequenceOutcome::DeviceHealthy)
        }
        S::StatusPending
        | S::DeviceHealthy
        | S::DeviceError
        | S::RecoveryMode(_)
        | S::RecoveryPending(_)
        | S::RunningRecoveryImage => match activation {
            RecoveryImageActivation::DoNotActivateRecoveryImage => {
                Transition::WaitForRecoveryStatus
            }
            RecoveryImageActivation::ActivateRecoveryImage => {
                Transition::ActivateReadRecoveryStatus
            }
        },
    })
}

#[cfg(test)]
mod tests {
    use openprot_ocp_recovery_api::regs::{RecoveryReason, RecoveryReasonCode, ReportedState};

    use super::{decide_device_status, Transition};
    use crate::{SequenceOutcome, SequenceWait};

    const REASON: RecoveryReasonCode =
        RecoveryReasonCode::spec(RecoveryReason::NoBootFailureDetected);

    #[test]
    fn decide_device_status_returns_the_transition_for_each_reported_state() {
        use ReportedState as S;
        #[rustfmt::skip]
        let rows = [
            // DEVICE_STATUS reports       the step
            (S::StatusPending,             Transition::Wait(SequenceWait::ReadDeviceStatus(S::StatusPending))),
            (S::DeviceHealthy,             Transition::Done(SequenceOutcome::DeviceHealthy)),
            (S::DeviceError,               Transition::Wait(SequenceWait::ReadDeviceStatus(S::DeviceError))),
            (S::RecoveryMode(REASON),      Transition::ReadProtCapForPush),
            (S::RecoveryPending(REASON),   Transition::Wait(SequenceWait::ReadDeviceStatus(S::RecoveryPending(REASON)))),
            (S::RunningRecoveryImage,      Transition::Done(SequenceOutcome::DeviceHealthy)),
            (S::BootFailure(REASON),       Transition::Done(SequenceOutcome::DeviceFailed { state: S::BootFailure(REASON) })),
            (S::FatalError,                Transition::Done(SequenceOutcome::DeviceFailed { state: S::FatalError })),
        ];
        for (state, expected) in rows {
            assert_eq!(decide_device_status(state), expected, "state {state:?}");
        }
    }
}
