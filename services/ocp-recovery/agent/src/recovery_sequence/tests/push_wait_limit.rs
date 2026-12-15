// Licensed under the Apache-2.0 license
// SPDX-License-Identifier: Apache-2.0

//! The tests of the push wait limit, which ends the sequence with
//! `SequenceError::PushWaitLimit`.

use super::*;

#[test]
fn a_wait_after_max_push_waits_ends_the_sequence_with_push_wait_limit() {
    for wait in [FifoPushWait::FifoResetPending, FifoPushWait::FifoNotEmpty] {
        let (mut steps, access) = until_push_wait(wait);
        steps.extend(push_waits(access, wait, TEST_MAX_PUSH_WAITS));
        steps.extend([
            (
                Some(access()),
                ended_with(SequenceError::PushWaitLimit(wait)),
            ),
            (None, ended()),
        ]);
        run_sequence(
            default_sequence().with_push_wait_limit(MaxPushWaits::new(TEST_MAX_PUSH_WAITS)),
            steps,
        );
    }
}

#[test]
fn max_push_waits_of_0_ends_the_sequence_with_push_wait_limit_at_the_first_wait() {
    let wait = FifoPushWait::FifoNotEmpty;
    let (mut steps, access) = until_push_wait(wait);
    steps.extend([
        (
            Some(access()),
            ended_with(SequenceError::PushWaitLimit(wait)),
        ),
        (None, ended()),
    ]);
    run_sequence(
        default_sequence().with_push_wait_limit(MaxPushWaits::new(0)),
        steps,
    );
}

#[test]
fn a_push_step_that_succeeds_without_a_wait_sets_the_count_of_waits_to_0() {
    let push_steps = push();
    let readback = first_read_of(&push_steps, RecoveryCommand::IndirectFifoCtrl);
    let fifo_status = first_read_of(&push_steps, RecoveryCommand::IndirectFifoStatus);
    let (mut steps, _) = until_push_wait(FifoPushWait::FifoResetPending);
    steps.extend(push_waits(
        fifo_reset_pending,
        FifoPushWait::FifoResetPending,
        TEST_MAX_PUSH_WAITS,
    ));
    // The readback with the reset byte cleared returns `Continue`, so the
    // count of waits starts again at 0 for the waits on the FIFO status.
    steps.extend(push_steps[readback..fifo_status].iter().cloned());
    steps.extend(push_waits(
        fifo_not_empty,
        FifoPushWait::FifoNotEmpty,
        TEST_MAX_PUSH_WAITS,
    ));
    // `push` scripts 1 wait on the FIFO status, which the waits above
    // replace, then the chunk steps.
    steps.extend(push_steps[fifo_status + 1..].iter().cloned());
    run_sequence(
        default_sequence().with_push_wait_limit(MaxPushWaits::new(TEST_MAX_PUSH_WAITS)),
        steps,
    );
}

#[test]
fn waits_before_each_chunk_up_to_max_push_waits_push_the_image() {
    // `FURTHER_IMAGE` has 2 chunks, so the waits of the push add up to twice
    // the limit, while each run of waits before a chunk stays at the limit.
    let source = TestSource::new([(0, FURTHER_IMAGE.as_slice())]);
    let mut steps = until_request();
    for step in push_of(&FURTHER_IMAGE) {
        let reads_fifo_status = matches!(
            &step.0,
            Some(ExpectedRegisterAccess::Read(
                RecoveryCommand::IndirectFifoStatus,
                _
            ))
        );
        if reads_fifo_status && step.1 == CONTINUE {
            // The read of an empty FIFO before a chunk.
            steps.extend(push_waits(
                fifo_not_empty,
                FifoPushWait::FifoNotEmpty,
                TEST_MAX_PUSH_WAITS,
            ));
            steps.push(step);
        } else if !reads_fifo_status {
            // `push_of` scripts 1 wait on the FIFO status, which the waits
            // above replace.
            steps.push(step);
        }
    }
    run_sequence(
        from_source(&source).with_push_wait_limit(MaxPushWaits::new(TEST_MAX_PUSH_WAITS)),
        steps,
    );
}

#[test]
fn a_failed_push_step_keeps_the_count_of_waits() {
    let wait = FifoPushWait::FifoNotEmpty;
    let (mut steps, access) = until_push_wait(wait);
    steps.extend(push_waits(access, wait, TEST_MAX_PUSH_WAITS));
    steps.extend([
        (
            Some(ExpectedRegisterAccess::BusFault(
                RecoveryCommand::IndirectFifoStatus,
            )),
            repeating(SequenceError::Push(FifoPushError::Register(
                AgentError::Access {
                    command: RecoveryCommand::IndirectFifoStatus,
                    error: BusFault,
                },
            ))),
        ),
        (
            Some(access()),
            ended_with(SequenceError::PushWaitLimit(wait)),
        ),
        (None, ended()),
    ]);
    run_sequence(
        default_sequence().with_push_wait_limit(MaxPushWaits::new(TEST_MAX_PUSH_WAITS)),
        steps,
    );
}

#[test]
fn a_sequence_without_max_push_waits_keeps_waiting() {
    for wait in [FifoPushWait::FifoResetPending, FifoPushWait::FifoNotEmpty] {
        let (mut steps, access) = until_push_wait(wait);
        steps.extend(push_waits(access, wait, WAITS_WITHOUT_LIMIT));
        run(steps);
    }
}
