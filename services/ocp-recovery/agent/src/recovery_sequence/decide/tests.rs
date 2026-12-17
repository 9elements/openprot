// Licensed under the Apache-2.0 license
// SPDX-License-Identifier: Apache-2.0

//! Tables of [`RecoverySequence::decide`] without a `ScriptedDevice`: each
//! row names the phase, the observation, the next phase, the effect of the
//! next phase and the result of the step.

use openprot_ocp_recovery_api::regs::{
    ComponentMemorySpace, ProtocolError, RecoveryImageActivation, RecoveryImageIndex,
    RecoveryReason, RecoveryReasonCode, ReportedState,
};
use openprot_ocp_recovery_api::RecoveryCommand;

use super::{Effect, Observation, Transition};
use crate::recovery_sequence::Phase;
use crate::script::BusFault;
use crate::{
    ActivationCount, AgentError, FifoChunkCap, ImageLookup, ImageSizeAlignment, MaxActivationCount,
    RecoveryImageSource, RecoverySequence, SequenceError, SequenceOutcome, SequenceProgress,
    SequenceWait,
};

type StepResult = Result<SequenceProgress, SequenceError<BusFault>>;

/// The component memory space of the sequence. No row pushes an image, so
/// any value serves.
const CMS: ComponentMemorySpace = ComponentMemorySpace::new(0);
/// The activation limit of the sequence. The rows activate at most once.
const MAX_ACTIVATIONS: MaxActivationCount = MaxActivationCount::new(1);
const REASON: RecoveryReasonCode = RecoveryReasonCode::spec(RecoveryReason::NoBootFailureDetected);
const NO_ERROR: ProtocolError = ProtocolError::NoProtocolError;
const PROTOCOL_ERROR: ProtocolError = ProtocolError::UnsupportedCommand;
const CONTINUE: StepResult = Ok(SequenceProgress::Continue);
const DO_NOT_ACTIVATE: RecoveryImageActivation =
    RecoveryImageActivation::DoNotActivateRecoveryImage;
const ACTIVATE: RecoveryImageActivation = RecoveryImageActivation::ActivateRecoveryImage;

/// An image source that knows no index. No row makes an `Image`
/// observation, so `decide` gets no lookup result from `NoImages`.
struct NoImages;

impl RecoveryImageSource for NoImages {
    fn image(&self, _index: RecoveryImageIndex) -> ImageLookup<'_> {
        ImageLookup::UnknownIndex
    }
}

fn sequence(source: &NoImages) -> RecoverySequence<'_> {
    RecoverySequence::new(
        source,
        CMS,
        ImageSizeAlignment::ENTRY,
        FifoChunkCap::UsableCapacity,
        MAX_ACTIVATIONS,
    )
}

fn done(outcome: SequenceOutcome) -> (Phase, Option<Effect>, StepResult) {
    (
        Phase::Done(outcome),
        None,
        Ok(SequenceProgress::Done(outcome)),
    )
}

fn ended(error: SequenceError<BusFault>) -> (Phase, Option<Effect>, StepResult) {
    (Phase::EndedWithError, None, Err(error))
}

#[test]
fn decide_after_the_first_device_status_read_returns_the_transition_for_each_state() {
    use ReportedState as S;
    let read = Phase::ReadDeviceStatus;
    let waiting = |state| {
        Ok(SequenceProgress::Waiting(SequenceWait::ReadDeviceStatus(
            state,
        )))
    };
    #[rustfmt::skip]
    let rows = [
        // DEVICE_STATUS reports       next phase                   effect of the next phase         step result
        (S::StatusPending,             (read,                       Some(Effect::ReadDeviceStatus),  waiting(S::StatusPending))),
        (S::DeviceHealthy,             done(SequenceOutcome::DeviceHealthy)),
        (S::DeviceError,               (read,                       Some(Effect::ReadDeviceStatus),  waiting(S::DeviceError))),
        (S::RecoveryMode(REASON),      (Phase::ReadProtCapForPush,  Some(Effect::ReadProtCap),       CONTINUE)),
        (S::RecoveryPending(REASON),   (read,                       Some(Effect::ReadDeviceStatus),  waiting(S::RecoveryPending(REASON)))),
        (S::RunningRecoveryImage,      done(SequenceOutcome::DeviceHealthy)),
        (S::BootFailure(REASON),       done(SequenceOutcome::DeviceFailed { state: S::BootFailure(REASON) })),
        (S::FatalError,                done(SequenceOutcome::DeviceFailed { state: S::FatalError })),
    ];
    let source = NoImages;
    for (state, (next, effect, result)) in rows {
        let observation: Observation<'_, BusFault> = Observation::DeviceStatus(state, NO_ERROR);
        let transition = sequence(&source).decide(read, observation);
        assert_eq!(transition, Transition { next, result }, "state {state:?}");
        assert_eq!(transition.effect(), effect, "state {state:?}");
    }
}

#[test]
fn decide_after_each_recovery_ctrl_write_returns_the_transition_and_the_activation_count() {
    use ReportedState as S;
    let write = Phase::WriteRecoveryCtrl;
    let confirm = Phase::ConfirmRecoveryCtrl;
    let access = || AgentError::Access {
        command: RecoveryCommand::DeviceStatus,
        error: BusFault,
    };
    let access_failed = || Observation::AccessFailed(access());
    let status = |state| Observation::DeviceStatus(state, NO_ERROR);
    let register = SequenceError::Register(access());
    let at_activation = SequenceError::RegisterAtActivation(access());
    let protocol = SequenceError::Protocol {
        activation: ACTIVATE,
        error: PROTOCOL_ERROR,
    };
    let rejected = Observation::DeviceStatus(S::DeviceError, PROTOCOL_ERROR);
    let healthy = SequenceOutcome::DeviceHealthy;
    let fatal = SequenceOutcome::DeviceFailed {
        state: S::FatalError,
    };
    #[rustfmt::skip]
    let rows = [
        // phase                    observation                       next phase                           effect of the next phase                           step result      activations
        (write(DO_NOT_ACTIVATE),    access_failed(),                  (write(DO_NOT_ACTIVATE),             Some(Effect::WriteRecoveryCtrl(DO_NOT_ACTIVATE)),  Err(register)),  0),
        (write(ACTIVATE),           access_failed(),                  ended(at_activation),                                                                                    0),
        (confirm(DO_NOT_ACTIVATE),  access_failed(),                  ended(register),                                                                                         0),
        (confirm(ACTIVATE),         access_failed(),                  ended(at_activation),                                                                                    0),
        (confirm(ACTIVATE),         rejected,                         ended(protocol),                                                                                         0),
        (confirm(DO_NOT_ACTIVATE),  status(S::DeviceHealthy),         done(healthy),                                                                                           0),
        (confirm(DO_NOT_ACTIVATE),  status(S::RecoveryMode(REASON)),  (Phase::WaitForRecoveryStatus,       Some(Effect::ReadRecoveryStatus),                  CONTINUE),       0),
        (confirm(ACTIVATE),         status(S::DeviceHealthy),         (Phase::ActivateReadRecoveryStatus,  Some(Effect::ReadRecoveryStatus),                  CONTINUE),       1),
        (confirm(ACTIVATE),         status(S::FatalError),            done(fatal),                                                                                             1),
    ];
    let source = NoImages;
    for (row, (phase, observation, (next, effect, result), activations)) in
        rows.into_iter().enumerate()
    {
        let mut sequence = sequence(&source);
        let transition = sequence.decide(phase, observation);
        assert_eq!(
            transition,
            Transition { next, result },
            "row {row}, phase {phase:?}"
        );
        assert_eq!(transition.effect(), effect, "row {row}, phase {phase:?}");
        let expected = (0..activations).fold(ActivationCount::NONE, |count, _| count.next());
        assert_eq!(
            sequence.activation_count(),
            expected,
            "row {row}, phase {phase:?}"
        );
    }
}

#[test]
fn decide_with_an_observation_execute_never_makes_for_the_phase_returns_sequence_ended() {
    let index = RecoveryImageIndex::new(0).expect("index 0 is a valid image index");
    let access = AgentError::Access {
        command: RecoveryCommand::RecoveryStatus,
        error: BusFault,
    };
    #[rustfmt::skip]
    let rows = [
        // phase                                  observation that `execute` never makes for the phase
        (Phase::ReadProtCap,                      Observation::RecoveryCtrlWritten),
        (Phase::Done(SequenceOutcome::Recovered), Observation::RecoveryCtrlWritten),
        (Phase::SelectImage(index),               Observation::AccessFailed(access)),
    ];
    let source = NoImages;
    for (phase, observation) in rows {
        let transition = sequence(&source).decide(phase, observation);
        let expected = Transition {
            next: Phase::EndedWithError,
            result: Err(SequenceError::SequenceEnded),
        };
        assert_eq!(transition, expected, "phase {phase:?}");
    }
}

#[test]
fn decide_in_push_image_without_a_started_push_returns_sequence_ended() {
    // `execute` returns `NoAccess` for `StepPush` when `push` is `None`,
    // which happens only if `step` moved to `PushImage` without
    // `SelectImage` starting a push.
    let source = NoImages;
    let observation: Observation<'_, BusFault> = Observation::NoAccess;
    let transition = sequence(&source).decide(Phase::PushImage, observation);
    let expected = Transition {
        next: Phase::EndedWithError,
        result: Err(SequenceError::SequenceEnded),
    };
    assert_eq!(transition, expected);
}
