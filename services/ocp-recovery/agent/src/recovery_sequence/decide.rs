// Licensed under the Apache-2.0 license
// SPDX-License-Identifier: Apache-2.0

//! [`RecoverySequence::decide`] with the [`Observation`] that the function
//! takes, the [`Transition`] that the function returns, and the [`Effect`]
//! that names the access of each phase.

use openprot_ocp_recovery_api::regs::{
    DeviceRecoveryStatus, ProtCap, ProtocolError, RecoveryImageActivation, RecoveryImageIndex,
    ReportedState,
};
use openprot_ocp_recovery_api::Capabilities;

use super::{is_failure, Phase, RecoverySequence, SequenceOutcome, SequenceWait};
use crate::{
    ActivationCount, AgentError, FifoImagePush, FifoPushError, FifoPushProgress, ImageLookup,
    SequenceError, SequenceProgress,
};

/// The answer to the access that an [`Effect`] names, which
/// `RecoverySequence::execute` makes and [`RecoverySequence::decide`] reads.
pub(super) enum Observation<'a, E> {
    /// A `PROT_CAP` read that parsed.
    ProtCap(ProtCap),
    /// A `DEVICE_STATUS` read that parsed: the reported state and the
    /// protocol error.
    DeviceStatus(ReportedState, ProtocolError),
    /// A `RECOVERY_STATUS` read that parsed: the recovery status and the
    /// image index.
    RecoveryStatus(DeviceRecoveryStatus, RecoveryImageIndex),
    /// The `RECOVERY_CTRL` write completed.
    RecoveryCtrlWritten,
    /// The register read or write of the phase failed.
    AccessFailed(AgentError<E>),
    /// The result of [`FifoImagePush::step`].
    Push(Result<FifoPushProgress, FifoPushError<E>>),
    /// The answer of the image source to the lookup of `SelectImage`.
    Image(ImageLookup<'a>),
    /// `Done` and `EndedWithError` make no access. `PushImage` without a
    /// stored push makes none either, which `decide` reads as a bug.
    NoAccess,
}

/// The register read or write, the image lookup or the push step that
/// `step` runs in a phase.
///
/// [`Phase::effect`] computes the effect from the phase, so the sequence
/// stores no effect. The step result (`Continue`, `Waiting`, `Done` or an
/// error) is part of [`Transition`] and not an effect, because `step` returns
/// the result to the caller and the shell executes no part of the result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Effect {
    /// Read `PROT_CAP`.
    ReadProtCap,
    /// Read `DEVICE_STATUS`.
    ReadDeviceStatus,
    /// Read `RECOVERY_STATUS`.
    ReadRecoveryStatus,
    /// Write `RECOVERY_CTRL` with the component memory space of the sequence,
    /// `UseRecoveryImageFromCms` and the activation.
    WriteRecoveryCtrl(RecoveryImageActivation),
    /// Look up the image for the index in the image source. The lookup reads
    /// no register, so `step` runs `LookUpImage` in the same call as the
    /// `RECOVERY_STATUS` read before.
    LookUpImage(RecoveryImageIndex),
    /// Run 1 step of the stored [`FifoImagePush`].
    StepPush,
}

impl Phase {
    /// The effect of a step in the phase, or `None` for `Done` and
    /// `EndedWithError`, which make no access.
    pub(super) const fn effect(self) -> Option<Effect> {
        match self {
            Phase::ReadProtCap | Phase::ReadProtCapForPush => Some(Effect::ReadProtCap),
            Phase::ReadDeviceStatus
            | Phase::ConfirmRecoveryCtrl(_)
            | Phase::WaitForRecoveryPending
            | Phase::ActivateReadDeviceStatus => Some(Effect::ReadDeviceStatus),
            Phase::WaitForRecoveryStatus | Phase::ActivateReadRecoveryStatus => {
                Some(Effect::ReadRecoveryStatus)
            }
            Phase::WriteRecoveryCtrl(activation) => Some(Effect::WriteRecoveryCtrl(activation)),
            Phase::SelectImage(index) => Some(Effect::LookUpImage(index)),
            Phase::PushImage => Some(Effect::StepPush),
            Phase::Done(_) | Phase::EndedWithError => None,
        }
    }
}

/// The phase after a step and the result that the step returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Transition<E> {
    pub(super) next: Phase,
    pub(super) result: Result<SequenceProgress, SequenceError<E>>,
}

impl<E> Transition<E> {
    /// The effect of the next step, which [`Phase::effect`] computes from
    /// `next`.
    pub(super) const fn effect(&self) -> Option<Effect> {
        self.next.effect()
    }

    fn advance(next: Phase) -> Self {
        Self {
            next,
            result: Ok(SequenceProgress::Continue),
        }
    }

    fn wait(next: Phase, wait: SequenceWait) -> Self {
        Self {
            next,
            result: Ok(SequenceProgress::Waiting(wait)),
        }
    }

    fn done(outcome: SequenceOutcome) -> Self {
        Self {
            next: Phase::Done(outcome),
            result: Ok(SequenceProgress::Done(outcome)),
        }
    }

    fn end(error: SequenceError<E>) -> Self {
        Self {
            next: Phase::EndedWithError,
            result: Err(error),
        }
    }

    /// Keeps the phase, so the next step repeats the access.
    fn repeat(phase: Phase, error: SequenceError<E>) -> Self {
        Self {
            next: phase,
            result: Err(error),
        }
    }

    /// The transition for a phase and an observation that
    /// `RecoverySequence::execute` never pairs. The sequence ends with
    /// `SequenceEnded`, so a bug in the shell ends the sequence and does not
    /// panic.
    fn unexpected() -> Self {
        Self::end(SequenceError::SequenceEnded)
    }
}

impl<'a> RecoverySequence<'a> {
    /// Decides the next phase and the result of the step from the phase and
    /// the answer to the access of the phase, without a register access.
    ///
    /// `decide` has the form of `Rot::handle` in the orchestrator state
    /// machine, with [`Phase`] for `State` and [`Observation`] for `Event`.
    /// `decide` also writes the sequence state that the phases share: the
    /// Maximum Response Time from each `PROT_CAP` that parses, the activation
    /// count, and the push that `SelectImage` starts.
    pub(super) fn decide<E>(
        &mut self,
        phase: Phase,
        observation: Observation<'a, E>,
    ) -> Transition<E> {
        use ReportedState as S;
        match phase {
            Phase::ReadProtCap => match observation {
                Observation::ProtCap(cap) => {
                    self.check_prot_cap(cap, Self::CAPABILITIES_FOR_STATUS, Phase::ReadDeviceStatus)
                }
                Observation::AccessFailed(error) => Transition::repeat(phase, error.into()),
                Observation::DeviceStatus(..)
                | Observation::RecoveryStatus(..)
                | Observation::RecoveryCtrlWritten
                | Observation::Push(_)
                | Observation::Image(_)
                | Observation::NoAccess => Transition::unexpected(),
            },
            Phase::ReadDeviceStatus => match observation {
                Observation::DeviceStatus(state, _) => match state {
                    S::DeviceHealthy | S::RunningRecoveryImage => {
                        Transition::done(SequenceOutcome::DeviceHealthy)
                    }
                    S::RecoveryMode(_) => Transition::advance(Phase::ReadProtCapForPush),
                    S::BootFailure(_) | S::FatalError => {
                        Transition::done(SequenceOutcome::DeviceFailed { state })
                    }
                    S::StatusPending | S::DeviceError | S::RecoveryPending(_) => {
                        Transition::wait(phase, SequenceWait::ReadDeviceStatus(state))
                    }
                },
                Observation::AccessFailed(error) => Transition::repeat(phase, error.into()),
                Observation::ProtCap(_)
                | Observation::RecoveryStatus(..)
                | Observation::RecoveryCtrlWritten
                | Observation::Push(_)
                | Observation::Image(_)
                | Observation::NoAccess => Transition::unexpected(),
            },
            Phase::ReadProtCapForPush => match observation {
                Observation::ProtCap(cap) => self.check_prot_cap(
                    cap,
                    Self::CAPABILITIES_FOR_PUSH,
                    Phase::WriteRecoveryCtrl(RecoveryImageActivation::DoNotActivateRecoveryImage),
                ),
                Observation::AccessFailed(error) => Transition::repeat(phase, error.into()),
                Observation::DeviceStatus(..)
                | Observation::RecoveryStatus(..)
                | Observation::RecoveryCtrlWritten
                | Observation::Push(_)
                | Observation::Image(_)
                | Observation::NoAccess => Transition::unexpected(),
            },
            Phase::WriteRecoveryCtrl(activation) => match observation {
                Observation::RecoveryCtrlWritten => {
                    Transition::advance(Phase::ConfirmRecoveryCtrl(activation))
                }
                Observation::AccessFailed(error) => match activation {
                    RecoveryImageActivation::DoNotActivateRecoveryImage => {
                        Transition::repeat(phase, error.into())
                    }
                    RecoveryImageActivation::ActivateRecoveryImage => {
                        Transition::end(SequenceError::RegisterAtActivation(error))
                    }
                },
                Observation::ProtCap(_)
                | Observation::DeviceStatus(..)
                | Observation::RecoveryStatus(..)
                | Observation::Push(_)
                | Observation::Image(_)
                | Observation::NoAccess => Transition::unexpected(),
            },
            Phase::ConfirmRecoveryCtrl(activation) => match observation {
                Observation::DeviceStatus(state, error) => {
                    self.confirm_recovery_ctrl(activation, state, error)
                }
                Observation::AccessFailed(error) => Transition::end(match activation {
                    RecoveryImageActivation::DoNotActivateRecoveryImage => error.into(),
                    RecoveryImageActivation::ActivateRecoveryImage => {
                        SequenceError::RegisterAtActivation(error)
                    }
                }),
                Observation::ProtCap(_)
                | Observation::RecoveryStatus(..)
                | Observation::RecoveryCtrlWritten
                | Observation::Push(_)
                | Observation::Image(_)
                | Observation::NoAccess => Transition::unexpected(),
            },
            Phase::WaitForRecoveryStatus => match observation {
                Observation::RecoveryStatus(status, index) => {
                    self.wait_for_recovery_status(status, index)
                }
                Observation::AccessFailed(error) => Transition::repeat(phase, error.into()),
                Observation::ProtCap(_)
                | Observation::DeviceStatus(..)
                | Observation::RecoveryCtrlWritten
                | Observation::Push(_)
                | Observation::Image(_)
                | Observation::NoAccess => Transition::unexpected(),
            },
            Phase::SelectImage(index) => match observation {
                Observation::Image(ImageLookup::Ready(image)) => {
                    match FifoImagePush::new(image, self.cms, self.alignment, self.cap) {
                        Ok(push) => {
                            self.push = Some(push);
                            Transition::advance(Phase::PushImage)
                        }
                        Err(error) => Transition::end(SequenceError::ImageSize { index, error }),
                    }
                }
                Observation::Image(ImageLookup::NotReady) => Transition::wait(
                    Phase::WaitForRecoveryStatus,
                    SequenceWait::ImageNotReady(index),
                ),
                Observation::Image(ImageLookup::UnknownIndex) => {
                    Transition::end(SequenceError::NoImageForIndex(index))
                }
                Observation::ProtCap(_)
                | Observation::DeviceStatus(..)
                | Observation::RecoveryStatus(..)
                | Observation::RecoveryCtrlWritten
                | Observation::AccessFailed(_)
                | Observation::Push(_)
                | Observation::NoAccess => Transition::unexpected(),
            },
            Phase::PushImage => match observation {
                Observation::Push(Ok(FifoPushProgress::Pushed)) => {
                    Transition::advance(Phase::WaitForRecoveryPending)
                }
                Observation::Push(Ok(FifoPushProgress::Waiting(wait))) => {
                    Transition::wait(phase, SequenceWait::PushImage(wait))
                }
                Observation::Push(Ok(FifoPushProgress::Continue)) => Transition::advance(phase),
                Observation::Push(Ok(FifoPushProgress::ChunkWritten(entry_count))) => Transition {
                    next: phase,
                    result: Ok(SequenceProgress::ChunkWritten(entry_count)),
                },
                // An earlier step returned the error that ended the push, so
                // the sequence ends and returns `SequenceEnded` from now on.
                Observation::Push(Err(FifoPushError::PushFailed)) => {
                    Transition::end(SequenceError::SequenceEnded)
                }
                Observation::Push(Err(error)) => Transition::repeat(phase, error.into()),
                Observation::ProtCap(_)
                | Observation::DeviceStatus(..)
                | Observation::RecoveryStatus(..)
                | Observation::RecoveryCtrlWritten
                | Observation::AccessFailed(_)
                | Observation::Image(_)
                | Observation::NoAccess => Transition::unexpected(),
            },
            Phase::WaitForRecoveryPending => match observation {
                Observation::DeviceStatus(state, _) => match state {
                    S::RecoveryPending(_) => Transition::advance(Phase::WriteRecoveryCtrl(
                        RecoveryImageActivation::ActivateRecoveryImage,
                    )),
                    S::BootFailure(_) | S::FatalError => {
                        Transition::done(SequenceOutcome::DeviceFailed { state })
                    }
                    S::StatusPending
                    | S::DeviceHealthy
                    | S::DeviceError
                    | S::RecoveryMode(_)
                    | S::RunningRecoveryImage => {
                        Transition::wait(phase, SequenceWait::WaitForRecoveryPending(state))
                    }
                },
                Observation::AccessFailed(error) => Transition::repeat(phase, error.into()),
                Observation::ProtCap(_)
                | Observation::RecoveryStatus(..)
                | Observation::RecoveryCtrlWritten
                | Observation::Push(_)
                | Observation::Image(_)
                | Observation::NoAccess => Transition::unexpected(),
            },
            Phase::ActivateReadRecoveryStatus => match observation {
                Observation::RecoveryStatus(DeviceRecoveryStatus::RecoverySuccessful, _) => {
                    Transition::done(SequenceOutcome::Recovered)
                }
                Observation::RecoveryStatus(state, image) if is_failure(state) => {
                    Transition::done(SequenceOutcome::Failed { state, image })
                }
                Observation::RecoveryStatus(..) => {
                    Transition::advance(Phase::ActivateReadDeviceStatus)
                }
                Observation::AccessFailed(error) => Transition::repeat(phase, error.into()),
                Observation::ProtCap(_)
                | Observation::DeviceStatus(..)
                | Observation::RecoveryCtrlWritten
                | Observation::Push(_)
                | Observation::Image(_)
                | Observation::NoAccess => Transition::unexpected(),
            },
            Phase::ActivateReadDeviceStatus => match observation {
                Observation::DeviceStatus(state, _) => match state {
                    S::DeviceHealthy | S::RunningRecoveryImage => {
                        Transition::done(SequenceOutcome::Recovered)
                    }
                    S::BootFailure(_) | S::FatalError => {
                        Transition::done(SequenceOutcome::DeviceFailed { state })
                    }
                    S::RecoveryMode(_) => Transition::advance(Phase::WaitForRecoveryStatus),
                    S::StatusPending | S::DeviceError | S::RecoveryPending(_) => Transition::wait(
                        Phase::ActivateReadRecoveryStatus,
                        SequenceWait::Activate(state),
                    ),
                },
                Observation::AccessFailed(error) => Transition::repeat(phase, error.into()),
                Observation::ProtCap(_)
                | Observation::RecoveryStatus(..)
                | Observation::RecoveryCtrlWritten
                | Observation::Push(_)
                | Observation::Image(_)
                | Observation::NoAccess => Transition::unexpected(),
            },
            Phase::Done(outcome) => match observation {
                Observation::NoAccess => Transition::done(outcome),
                Observation::ProtCap(_)
                | Observation::DeviceStatus(..)
                | Observation::RecoveryStatus(..)
                | Observation::RecoveryCtrlWritten
                | Observation::AccessFailed(_)
                | Observation::Push(_)
                | Observation::Image(_) => Transition::unexpected(),
            },
            Phase::EndedWithError => match observation {
                Observation::NoAccess => Transition::end(SequenceError::SequenceEnded),
                Observation::ProtCap(_)
                | Observation::DeviceStatus(..)
                | Observation::RecoveryStatus(..)
                | Observation::RecoveryCtrlWritten
                | Observation::AccessFailed(_)
                | Observation::Push(_)
                | Observation::Image(_) => Transition::unexpected(),
            },
        }
    }

    // ========================================================================
    // Decisions that take more than a match arm
    // ========================================================================

    fn check_prot_cap<E>(
        &mut self,
        cap: ProtCap,
        required: Capabilities,
        next: Phase,
    ) -> Transition<E> {
        self.max_response_time = Some(cap.max_response_time());
        let missing = required.difference(cap.capabilities());
        if !missing.is_empty() {
            return Transition::end(SequenceError::MissingCapabilities(missing));
        }
        Transition::advance(next)
    }

    fn confirm_recovery_ctrl<E>(
        &mut self,
        activation: RecoveryImageActivation,
        state: ReportedState,
        error: ProtocolError,
    ) -> Transition<E> {
        if error != ProtocolError::NoProtocolError {
            return Transition::end(SequenceError::Protocol { activation, error });
        }
        use ReportedState as S;
        let next = match activation {
            RecoveryImageActivation::DoNotActivateRecoveryImage => Phase::WaitForRecoveryStatus,
            RecoveryImageActivation::ActivateRecoveryImage => {
                self.activation_count = self.activation_count.next();
                Phase::ActivateReadRecoveryStatus
            }
        };
        match state {
            S::BootFailure(_) | S::FatalError => {
                Transition::done(SequenceOutcome::DeviceFailed { state })
            }
            // Only the write before the first push carries
            // `DoNotActivateRecoveryImage`, so the Recovery Agent has pushed
            // no image yet.
            S::DeviceHealthy | S::RunningRecoveryImage
                if activation == RecoveryImageActivation::DoNotActivateRecoveryImage =>
            {
                Transition::done(SequenceOutcome::DeviceHealthy)
            }
            S::StatusPending
            | S::DeviceHealthy
            | S::DeviceError
            | S::RecoveryMode(_)
            | S::RecoveryPending(_)
            | S::RunningRecoveryImage => Transition::advance(next),
        }
    }

    fn wait_for_recovery_status<E>(
        &self,
        status: DeviceRecoveryStatus,
        index: RecoveryImageIndex,
    ) -> Transition<E> {
        let activated = self.activation_count != ActivationCount::NONE;
        match status {
            DeviceRecoveryStatus::AwaitingRecoveryImage => {
                if self.activation_count.get() >= self.limit.get() {
                    Transition::end(SequenceError::ActivationLimit(index))
                } else {
                    Transition::advance(Phase::SelectImage(index))
                }
            }
            // Before the first activation, the sequence waits on
            // `RecoverySuccessful` and on a failure state, as `ActivationCount`
            // describes.
            DeviceRecoveryStatus::RecoverySuccessful if activated => {
                Transition::done(SequenceOutcome::Recovered)
            }
            state if is_failure(state) && activated => Transition::done(SequenceOutcome::Failed {
                state,
                image: index,
            }),
            state => Transition::wait(
                Phase::WaitForRecoveryStatus,
                SequenceWait::WaitForRecoveryStatus {
                    state,
                    image: index,
                },
            ),
        }
    }
}

#[cfg(test)]
mod tests;
