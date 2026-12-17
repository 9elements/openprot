// Licensed under the Apache-2.0 license
// SPDX-License-Identifier: Apache-2.0

//! The decision functions of [`RecoverySequence`]: each function takes the
//! parsed register that the access of a phase returned and returns the next
//! phase and the progress of the step. The functions make no register access
//! and call no image source, so a test calls a decision function without a
//! `RegisterAccess`.
//!
//! A decision function returns `Err` only for an error that ends the
//! sequence. The phase handler in `recovery_sequence.rs` returns the error of
//! a failed register access and calls no decision function.
//!
//! [`RecoverySequence`]: super::RecoverySequence

use openprot_ocp_recovery_api::regs::{
    DeviceRecoveryStatus, ProtocolError, RecoveryImageActivation, RecoveryImageIndex, ReportedState,
};
use openprot_ocp_recovery_api::Capabilities;

use super::{
    is_failure, ActivationCount, MaxActivationCount, Phase, SequenceError, SequenceOutcome,
    SequenceProgress, SequenceWait,
};

/// The next phase and the progress that the step returns.
pub(super) type Next = (Phase, SequenceProgress);

/// The next phase, or the error that ends the sequence.
pub(super) type Decision<E> = Result<Next, SequenceError<E>>;

/// Moves to `next` and returns `Continue`.
const fn advance(next: Phase) -> Next {
    (next, SequenceProgress::Continue)
}

/// Moves to `next` and returns `Waiting` with `wait`.
const fn wait(next: Phase, wait: SequenceWait) -> Next {
    (next, SequenceProgress::Waiting(wait))
}

/// Ends the sequence with `outcome`.
const fn done(outcome: SequenceOutcome) -> Next {
    (Phase::Done(outcome), SequenceProgress::Done(outcome))
}

/// Decides the step after a `PROT_CAP` read that reports `capabilities`:
/// `next` when `capabilities` holds every bit of `required`.
pub(super) fn decide_prot_cap<E>(
    required: Capabilities,
    capabilities: Capabilities,
    next: Phase,
) -> Decision<E> {
    let missing = required.difference(capabilities);
    if !missing.is_empty() {
        return Err(SequenceError::MissingCapabilities(missing));
    }
    Ok(advance(next))
}

/// Decides the step after the `DEVICE_STATUS` read before the first
/// `RECOVERY_CTRL` write. No state ends the sequence with an error, so the
/// return type has no `Err`.
pub(super) fn decide_device_status(state: ReportedState) -> Next {
    use ReportedState as S;
    match state {
        S::DeviceHealthy | S::RunningRecoveryImage => done(SequenceOutcome::DeviceHealthy),
        S::RecoveryMode(_) => advance(Phase::ReadProtCapForPush),
        S::BootFailure(_) | S::FatalError => done(SequenceOutcome::DeviceFailed { state }),
        S::StatusPending | S::DeviceError | S::RecoveryPending(_) => wait(
            Phase::ReadDeviceStatus,
            SequenceWait::ReadDeviceStatus(state),
        ),
    }
}

/// Decides the step after the `DEVICE_STATUS` read that follows a
/// `RECOVERY_CTRL` write with `activation`. The handler raises the
/// activation count for every `Ok` after a write with the activation.
pub(super) fn decide_recovery_ctrl<E>(
    activation: RecoveryImageActivation,
    state: ReportedState,
    protocol_error: ProtocolError,
) -> Decision<E> {
    if protocol_error != ProtocolError::NoProtocolError {
        return Err(SequenceError::Protocol {
            activation,
            error: protocol_error,
        });
    }
    use ReportedState as S;
    Ok(match state {
        S::BootFailure(_) | S::FatalError => done(SequenceOutcome::DeviceFailed { state }),
        // Only the write before the first push carries
        // `DoNotActivateRecoveryImage`, so the Recovery Agent has pushed no
        // image yet.
        S::DeviceHealthy | S::RunningRecoveryImage
            if activation == RecoveryImageActivation::DoNotActivateRecoveryImage =>
        {
            done(SequenceOutcome::DeviceHealthy)
        }
        S::StatusPending
        | S::DeviceHealthy
        | S::DeviceError
        | S::RecoveryMode(_)
        | S::RecoveryPending(_)
        | S::RunningRecoveryImage => match activation {
            RecoveryImageActivation::DoNotActivateRecoveryImage => {
                advance(Phase::WaitForRecoveryStatus)
            }
            RecoveryImageActivation::ActivateRecoveryImage => {
                advance(Phase::ActivateReadRecoveryStatus)
            }
        },
    })
}

/// The step after a `RECOVERY_STATUS` read in `WaitForRecoveryStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RecoveryStatusDecision {
    /// The Device requests the image at the index, below the activation
    /// limit, so the handler looks up the image.
    LookUpImage(RecoveryImageIndex),
    /// The next phase and the progress, without a lookup.
    Next(Next),
}

/// Decides the step after the `RECOVERY_STATUS` read in
/// `WaitForRecoveryStatus`. The limit check comes before the lookup, so a
/// request after the limit ends the sequence also while the image source
/// returns [`ImageLookup::NotReady`].
///
/// [`ImageLookup::NotReady`]: crate::ImageLookup::NotReady
pub(super) fn decide_recovery_status<E>(
    state: DeviceRecoveryStatus,
    image: RecoveryImageIndex,
    activation_count: ActivationCount,
    limit: MaxActivationCount,
) -> Result<RecoveryStatusDecision, SequenceError<E>> {
    let activated = activation_count != ActivationCount::NONE;
    Ok(match state {
        DeviceRecoveryStatus::AwaitingRecoveryImage => {
            if activation_count.get() >= limit.get() {
                return Err(SequenceError::ActivationLimit(image));
            }
            RecoveryStatusDecision::LookUpImage(image)
        }
        // Before the first activation, the sequence waits on
        // `RecoverySuccessful` and on a failure state, as `ActivationCount`
        // describes.
        DeviceRecoveryStatus::RecoverySuccessful if activated => {
            RecoveryStatusDecision::Next(done(SequenceOutcome::Recovered))
        }
        state if is_failure(state) && activated => {
            RecoveryStatusDecision::Next(done(SequenceOutcome::Failed { state, image }))
        }
        state => RecoveryStatusDecision::Next(wait(
            Phase::WaitForRecoveryStatus,
            SequenceWait::WaitForRecoveryStatus { state, image },
        )),
    })
}

/// Decides the step after the `DEVICE_STATUS` read in
/// `WaitForRecoveryPending`.
pub(super) fn decide_recovery_pending(state: ReportedState) -> Next {
    use ReportedState as S;
    match state {
        S::RecoveryPending(_) => advance(Phase::WriteRecoveryCtrl(
            RecoveryImageActivation::ActivateRecoveryImage,
        )),
        S::BootFailure(_) | S::FatalError => done(SequenceOutcome::DeviceFailed { state }),
        S::StatusPending
        | S::DeviceHealthy
        | S::DeviceError
        | S::RecoveryMode(_)
        | S::RunningRecoveryImage => wait(
            Phase::WaitForRecoveryPending,
            SequenceWait::WaitForRecoveryPending(state),
        ),
    }
}

/// Decides the step after the `RECOVERY_STATUS` read in
/// `ActivateReadRecoveryStatus`.
pub(super) fn decide_activate_recovery_status(
    state: DeviceRecoveryStatus,
    image: RecoveryImageIndex,
) -> Next {
    match state {
        DeviceRecoveryStatus::RecoverySuccessful => done(SequenceOutcome::Recovered),
        state if is_failure(state) => done(SequenceOutcome::Failed { state, image }),
        _ => advance(Phase::ActivateReadDeviceStatus),
    }
}

/// Decides the step after the `DEVICE_STATUS` read in
/// `ActivateReadDeviceStatus`.
pub(super) fn decide_activate_device_status(state: ReportedState) -> Next {
    use ReportedState as S;
    match state {
        S::DeviceHealthy | S::RunningRecoveryImage => done(SequenceOutcome::Recovered),
        S::BootFailure(_) | S::FatalError => done(SequenceOutcome::DeviceFailed { state }),
        S::RecoveryMode(_) => advance(Phase::WaitForRecoveryStatus),
        S::StatusPending | S::DeviceError | S::RecoveryPending(_) => wait(
            Phase::ActivateReadRecoveryStatus,
            SequenceWait::Activate(state),
        ),
    }
}

#[cfg(test)]
mod tests;
