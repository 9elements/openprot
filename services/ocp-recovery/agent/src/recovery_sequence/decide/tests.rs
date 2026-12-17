// Licensed under the Apache-2.0 license
// SPDX-License-Identifier: Apache-2.0

//! Tables of the decision functions without a `ScriptedDevice`. Each row
//! names the parsed register, the next phase and the progress or the error.

use openprot_ocp_recovery_api::regs::{
    DeviceRecoveryStatus, ProtocolError, RecoveryImageActivation, RecoveryImageIndex,
    RecoveryReason, RecoveryReasonCode, ReportedState,
};
use openprot_ocp_recovery_api::Capabilities;

use super::{
    decide_activate_device_status, decide_activate_recovery_status, decide_device_status,
    decide_prot_cap, decide_recovery_ctrl, decide_recovery_pending, decide_recovery_status,
    Decision, Next, RecoveryStatusDecision,
};
use crate::recovery_sequence::Phase;
use crate::script::BusFault;
use crate::{
    ActivationCount, MaxActivationCount, SequenceError, SequenceOutcome, SequenceProgress,
    SequenceWait,
};

const REASON: RecoveryReasonCode = RecoveryReasonCode::spec(RecoveryReason::NoBootFailureDetected);
const NO_ERROR: ProtocolError = ProtocolError::NoProtocolError;
const PROTOCOL_ERROR: ProtocolError = ProtocolError::UnsupportedCommand;
const DO_NOT_ACTIVATE: RecoveryImageActivation =
    RecoveryImageActivation::DoNotActivateRecoveryImage;
const ACTIVATE: RecoveryImageActivation = RecoveryImageActivation::ActivateRecoveryImage;
/// The activation limit of the rows: 1 activation.
const LIMIT: MaxActivationCount = MaxActivationCount::new(1);
const CONTINUE: SequenceProgress = SequenceProgress::Continue;

fn to_done(outcome: SequenceOutcome) -> Next {
    (Phase::Done(outcome), SequenceProgress::Done(outcome))
}

fn image_index() -> RecoveryImageIndex {
    RecoveryImageIndex::new(0).expect("index 0 is a valid image index")
}

#[test]
fn decide_prot_cap_returns_the_next_phase_or_missing_capabilities() {
    let next = Phase::ReadDeviceStatus;
    let all = Capabilities::FIFO_CMS_SUPPORT.union(Capabilities::PUSH_C_IMAGE_SUPPORT);
    #[rustfmt::skip]
    let rows: [(Capabilities, Capabilities, Decision<BusFault>); 3] = [
        // required                        reported                         decision
        (Capabilities::DEVICE_STATUS,      Capabilities::DEVICE_STATUS,     Ok((next, CONTINUE))),
        (all,                              all,                             Ok((next, CONTINUE))),
        (all,                              Capabilities::FIFO_CMS_SUPPORT,
            Err(SequenceError::MissingCapabilities(Capabilities::PUSH_C_IMAGE_SUPPORT))),
    ];
    for (required, reported, expected) in rows {
        assert_eq!(
            decide_prot_cap(required, reported, next),
            expected,
            "{required:?} {reported:?}"
        );
    }
}

#[test]
fn decide_device_status_returns_the_next_phase_for_each_state() {
    use ReportedState as S;
    let wait = |state| {
        (
            Phase::ReadDeviceStatus,
            SequenceProgress::Waiting(SequenceWait::ReadDeviceStatus(state)),
        )
    };
    #[rustfmt::skip]
    let rows = [
        // state                       next
        (S::DeviceHealthy,             to_done(SequenceOutcome::DeviceHealthy)),
        (S::RunningRecoveryImage,      to_done(SequenceOutcome::DeviceHealthy)),
        (S::RecoveryMode(REASON),      (Phase::ReadProtCapForPush, CONTINUE)),
        (S::BootFailure(REASON),       to_done(SequenceOutcome::DeviceFailed { state: S::BootFailure(REASON) })),
        (S::FatalError,                to_done(SequenceOutcome::DeviceFailed { state: S::FatalError })),
        (S::StatusPending,             wait(S::StatusPending)),
        (S::DeviceError,               wait(S::DeviceError)),
        (S::RecoveryPending(REASON),   wait(S::RecoveryPending(REASON))),
    ];
    for (state, expected) in rows {
        assert_eq!(decide_device_status(state), expected, "{state:?}");
    }
}

#[test]
fn decide_recovery_ctrl_returns_the_next_phase_or_protocol() {
    use ReportedState as S;
    let failed = |state| Ok(to_done(SequenceOutcome::DeviceFailed { state }));
    let status = Ok((Phase::WaitForRecoveryStatus, CONTINUE));
    let activate = Ok((Phase::ActivateReadRecoveryStatus, CONTINUE));
    #[rustfmt::skip]
    let rows: [(RecoveryImageActivation, S, ProtocolError, Decision<BusFault>); 14] = [
        // activation     state                       protocol error   decision
        (DO_NOT_ACTIVATE, S::RecoveryMode(REASON),    NO_ERROR,        status),
        (DO_NOT_ACTIVATE, S::StatusPending,           NO_ERROR,        status),
        (DO_NOT_ACTIVATE, S::DeviceError,             NO_ERROR,        status),
        (DO_NOT_ACTIVATE, S::RecoveryPending(REASON), NO_ERROR,        status),
        (DO_NOT_ACTIVATE, S::DeviceHealthy,           NO_ERROR,        Ok(to_done(SequenceOutcome::DeviceHealthy))),
        (DO_NOT_ACTIVATE, S::RunningRecoveryImage,    NO_ERROR,        Ok(to_done(SequenceOutcome::DeviceHealthy))),
        (DO_NOT_ACTIVATE, S::BootFailure(REASON),     NO_ERROR,        failed(S::BootFailure(REASON))),
        (DO_NOT_ACTIVATE, S::RecoveryMode(REASON),    PROTOCOL_ERROR,
            Err(SequenceError::Protocol { activation: DO_NOT_ACTIVATE, error: PROTOCOL_ERROR })),
        (ACTIVATE,        S::DeviceHealthy,           NO_ERROR,        activate),
        (ACTIVATE,        S::RunningRecoveryImage,    NO_ERROR,        activate),
        (ACTIVATE,        S::StatusPending,           NO_ERROR,        activate),
        (ACTIVATE,        S::RecoveryPending(REASON), NO_ERROR,        activate),
        (ACTIVATE,        S::FatalError,              NO_ERROR,        failed(S::FatalError)),
        (ACTIVATE,        S::DeviceHealthy,           PROTOCOL_ERROR,
            Err(SequenceError::Protocol { activation: ACTIVATE, error: PROTOCOL_ERROR })),
    ];
    for (activation, state, protocol_error, expected) in rows {
        assert_eq!(
            decide_recovery_ctrl(activation, state, protocol_error),
            expected,
            "{activation:?} {state:?} {protocol_error:?}"
        );
    }
}

#[test]
fn decide_recovery_status_returns_the_lookup_the_next_phase_or_activation_limit() {
    use DeviceRecoveryStatus as R;
    use RecoveryStatusDecision as D;
    let image = image_index();
    let none = ActivationCount::NONE;
    let one = none.next();
    let wait = |state| {
        D::Next((
            Phase::WaitForRecoveryStatus,
            SequenceProgress::Waiting(SequenceWait::WaitForRecoveryStatus { state, image }),
        ))
    };
    #[rustfmt::skip]
    let rows: [(R, ActivationCount, Result<D, SequenceError<BusFault>>); 10] = [
        // state                          activation count  decision
        (R::AwaitingRecoveryImage,        none,             Ok(D::LookUpImage(image))),
        (R::AwaitingRecoveryImage,        one,              Err(SequenceError::ActivationLimit(image))),
        (R::RecoverySuccessful,           none,             Ok(wait(R::RecoverySuccessful))),
        (R::RecoverySuccessful,           one,              Ok(D::Next(to_done(SequenceOutcome::Recovered)))),
        (R::RecoveryFailed,               none,             Ok(wait(R::RecoveryFailed))),
        (R::RecoveryFailed,               one,
            Ok(D::Next(to_done(SequenceOutcome::Failed { state: R::RecoveryFailed, image })))),
        (R::RecoveryImageAuthenticationError, one,
            Ok(D::Next(to_done(SequenceOutcome::Failed { state: R::RecoveryImageAuthenticationError, image })))),
        (R::NotInRecoveryMode,            none,             Ok(wait(R::NotInRecoveryMode))),
        (R::BootingRecoveryImage,         one,              Ok(wait(R::BootingRecoveryImage))),
        (R::InvalidComponentAddressSpace, none,             Ok(wait(R::InvalidComponentAddressSpace))),
    ];
    for (state, count, expected) in rows {
        assert_eq!(
            decide_recovery_status(state, image, count, LIMIT),
            expected,
            "{state:?} {count:?}"
        );
    }
}

#[test]
fn decide_recovery_pending_returns_the_next_phase_for_each_state() {
    use ReportedState as S;
    let wait = |state| {
        (
            Phase::WaitForRecoveryPending,
            SequenceProgress::Waiting(SequenceWait::WaitForRecoveryPending(state)),
        )
    };
    #[rustfmt::skip]
    let rows = [
        // state                       next
        (S::RecoveryPending(REASON),   (Phase::WriteRecoveryCtrl(ACTIVATE), CONTINUE)),
        (S::BootFailure(REASON),       to_done(SequenceOutcome::DeviceFailed { state: S::BootFailure(REASON) })),
        (S::FatalError,                to_done(SequenceOutcome::DeviceFailed { state: S::FatalError })),
        (S::StatusPending,             wait(S::StatusPending)),
        (S::DeviceHealthy,             wait(S::DeviceHealthy)),
        (S::DeviceError,               wait(S::DeviceError)),
        (S::RecoveryMode(REASON),      wait(S::RecoveryMode(REASON))),
        (S::RunningRecoveryImage,      wait(S::RunningRecoveryImage)),
    ];
    for (state, expected) in rows {
        assert_eq!(decide_recovery_pending(state), expected, "{state:?}");
    }
}

#[test]
fn decide_activate_recovery_status_returns_the_next_phase_for_each_state() {
    use DeviceRecoveryStatus as R;
    let image = image_index();
    let read_device = (Phase::ActivateReadDeviceStatus, CONTINUE);
    let failed = |state| to_done(SequenceOutcome::Failed { state, image });
    #[rustfmt::skip]
    let rows = [
        // state                              next
        (R::RecoverySuccessful,               to_done(SequenceOutcome::Recovered)),
        (R::RecoveryFailed,                   failed(R::RecoveryFailed)),
        (R::RecoveryImageAuthenticationError, failed(R::RecoveryImageAuthenticationError)),
        (R::ErrorEnteringRecoveryMode,        failed(R::ErrorEnteringRecoveryMode)),
        (R::InvalidComponentAddressSpace,     failed(R::InvalidComponentAddressSpace)),
        (R::NotInRecoveryMode,                read_device),
        (R::AwaitingRecoveryImage,            read_device),
        (R::BootingRecoveryImage,             read_device),
    ];
    for (state, expected) in rows {
        assert_eq!(
            decide_activate_recovery_status(state, image),
            expected,
            "{state:?}"
        );
    }
}

#[test]
fn decide_activate_device_status_returns_the_next_phase_for_each_state() {
    use ReportedState as S;
    let wait = |state| {
        (
            Phase::ActivateReadRecoveryStatus,
            SequenceProgress::Waiting(SequenceWait::Activate(state)),
        )
    };
    #[rustfmt::skip]
    let rows = [
        // state                       next
        (S::DeviceHealthy,             to_done(SequenceOutcome::Recovered)),
        (S::RunningRecoveryImage,      to_done(SequenceOutcome::Recovered)),
        (S::BootFailure(REASON),       to_done(SequenceOutcome::DeviceFailed { state: S::BootFailure(REASON) })),
        (S::FatalError,                to_done(SequenceOutcome::DeviceFailed { state: S::FatalError })),
        (S::RecoveryMode(REASON),      (Phase::WaitForRecoveryStatus, CONTINUE)),
        (S::StatusPending,             wait(S::StatusPending)),
        (S::DeviceError,               wait(S::DeviceError)),
        (S::RecoveryPending(REASON),   wait(S::RecoveryPending(REASON))),
    ];
    for (state, expected) in rows {
        assert_eq!(decide_activate_device_status(state), expected, "{state:?}");
    }
}
