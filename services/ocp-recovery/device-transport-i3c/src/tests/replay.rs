// Licensed under the Apache-2.0 license
// SPDX-License-Identifier: Apache-2.0

//! Replay of frames captured from the AST1060 bus through the Device code.
//!
//! Each row of `CAPTURED` is the bytes of 1 private write as the target
//! received them, without the address byte, in hex. `replay` feeds the rows in
//! order through `serve_private_write` with a Device configured like the
//! AST1060 image (`target/ast10x0/tests/ocp_recovery_device/config.rs`) and
//! prints, for each row, what the Device did, which response frame it staged
//! and which protocol error `DEVICE_STATUS` then holds. The run has no timing:
//! it cannot show a read that arrives too early or a full write queue.
//!
//! To replay a capture, replace the rows of `CAPTURED` and set `ADDRESS` to the
//! dynamic address the Recovery Agent used, then run
//! `bazel test //services/ocp-recovery/device-transport-i3c:ocp_recovery_transport_i3c_test --test_output=all --test_arg=replay`.

use super::*;
/// The dynamic address of the Device on the captured bus.
const ADDRESS: u8 = 0x08;

/// The most FIFO entries of 1 write that fit the 64-byte capture of the
/// interrupt service of the image: (64 - command - length - PEC) / 4.
const IMAGE_MAX_TRANSFER_ENTRIES: u32 = 15;

/// What a row is expected to do. `None` prints the result without a check.
#[derive(Clone, Copy)]
enum Expect {
    None,
    /// A read select that stages a payload of this many bytes.
    Staged(usize),
    /// A read select that repeats the command of a frame still unread, so the
    /// Device keeps the frame.
    Kept,
    /// A frame the Device discards.
    Discarded,
}

/// The frames of the capture: `(label, frame in hex, expected)`.
///
/// The rows below are the read selects the Recovery Agent probe of the
/// hardware test sent at address 0x08, followed by a repeat of a select with
/// no read in between and 2 frames with a wrong PEC.
const CAPTURED: &[(&str, &str, Expect)] = &[
    ("PROT_CAP", "22b9", Expect::Staged(15)),
    ("DEVICE_ID", "23be", Expect::Staged(24)),
    ("DEVICE_STATUS", "24ab", Expect::None),
    ("RECOVERY_STATUS", "27a2", Expect::Staged(2)),
    ("INDIRECT_FIFO_STATUS", "2e9d", Expect::Staged(20)),
    ("PROT_CAP, frame above unread", "22b9", Expect::Staged(15)),
    ("PROT_CAP again, frame unread", "22b9", Expect::Kept),
    ("PROT_CAP, wrong PEC", "22b8", Expect::Discarded),
    ("DEVICE_STATUS after the wrong PEC", "24ab", Expect::None),
];

fn from_hex(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("the capture holds hex digits"))
        .collect()
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A Device configured like the image of the AST1060.
fn image_device() -> Device {
    let max_transfer_size = FifoEntryCount::new(IMAGE_MAX_TRANSFER_ENTRIES);
    let indirect_fifo_status = IndirectFifoStatus::code_region(
        FifoSize {
            entry_count: FifoEntryCount::new(
                max_transfer_size.get() + IndirectFifoStatus::RESERVED_ENTRY_COUNT,
            ),
        },
        MaxTransferSize {
            entry_count: max_transfer_size,
        },
    )
    .expect("the sizes are a valid code region");
    let config = RecoveryDeviceConfig {
        capabilities: Capabilities::IDENTIFICATION
            | Capabilities::DEVICE_STATUS
            | Capabilities::PUSH_C_IMAGE_SUPPORT
            | Capabilities::FLASHLESS_BOOT
            | Capabilities::FIFO_CMS_SUPPORT,
        cms_count: CMS_COUNT,
        max_response_time: MaxResponseTime { exponent: 0 },
        heartbeat_period: HeartbeatPeriod::NOT_SUPPORTED,
        device_id: &[0u8; 24],
        indirect_fifo_status,
    };
    let device = RefCell::new(RecoveryDeviceServer::new(config, Staging::new()));
    let mut flow = RecoveryFlow::new(FlowLoopback::new(&device));
    flow.set_device_state(ReportedState::RecoveryMode(REASON))
        .expect("the loopback serves the device state");
    flow.set_recovery_status(DeviceRecoveryStatus::AwaitingRecoveryImage, FIRST_IMAGE)
        .expect("the loopback serves the recovery status");
    device.into_inner()
}

#[test]
fn replay() {
    let mut device = image_device();
    let mut bus = MockBus::default();
    let mut staged = StagedReadSelect::default();
    let address = DynamicAddress::try_from(ADDRESS).expect("ADDRESS is a dynamic address");

    let mut mismatches: Vec<String> = Vec::new();
    for (label, hex, expect) in CAPTURED {
        let frame = from_hex(hex);
        let calls_before = bus.calls.len();
        let outcome = serve_private_write(
            &mut device,
            &mut bus,
            &mut staged,
            &SoftwarePec,
            address,
            &frame,
        );
        println!("{label}: frame {hex} -> {outcome:?}");
        for call in &bus.calls[calls_before..] {
            match call {
                BusCall::Discarded => println!("    bus: discard the staged frame"),
                BusCall::Staged(response) => {
                    println!(
                        "    bus: stage {} bytes {}",
                        response.len(),
                        to_hex(response)
                    );
                }
            }
        }
        println!("    protocol error now: {:?}", protocol_error(&mut device));

        match (expect, outcome) {
            (Expect::None, _) => {}
            (Expect::Staged(len), Ok(FrameOutcome::ReadStaged { payload_len })) => {
                if payload_len != *len {
                    mismatches.push(format!("{label}: payload of {payload_len} bytes"));
                }
            }
            (Expect::Kept, Ok(FrameOutcome::ReadKept)) => {}
            (Expect::Discarded, Ok(FrameOutcome::Discarded(_))) => {}
            (_, other) => mismatches.push(format!("{label}: {other:?}")),
        }
    }
    assert_eq!(mismatches, Vec::<String>::new());
}
