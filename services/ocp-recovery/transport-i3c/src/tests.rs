// Licensed under the Apache-2.0 license
// SPDX-License-Identifier: Apache-2.0

use super::*;
use openprot_ocp_recovery_api::command::{RecoveryCommand, Transport, MAX_REGISTER_RESPONSE};
use openprot_ocp_recovery_api::regs::{
    Capabilities, ComponentMemorySpace, DeviceStatus, FifoEntries, FifoReset, FifoSize,
    HeartbeatPeriod, IndirectFifoCtrl, IndirectFifoStatus, MaxResponseTime, MaxTransfer, ProtCap,
    ProtocolError, ReasonCode, RecoveryImageActivation, RecoveryReason, RecoveryRegister,
    ReportedState, FIFO_ENTRY_BYTES,
};
use openprot_ocp_recovery_server::RamStaging;
use util_io::ByteSource;
use util_pec::SoftwarePec;
use zerocopy::little_endian::U16;
use zerocopy::IntoBytes;

/// The address of the vectors below, with the address bytes 0xa4 and 0xa5.
const ADDRESS: u8 = 0x52;

const STAGING_CAPACITY: usize = 0x100;

/// An image of 1 FIFO entry, which holds the 4-byte payloads of the writes
/// below.
const ANNOUNCED_ENTRIES: u32 = 1;

/// The FIFO entries of 1 `INDIRECT_FIFO_DATA` write the interface accepts.
const MAX_TRANSFER_ENTRIES: u32 = 20;

const REASON: ReasonCode = ReasonCode::spec(RecoveryReason::FlashlessStreamingBoot);

type Staging = RamStaging<STAGING_CAPACITY>;

/// The payload limit of the mock bus: the max write length without the command
/// code, the length field and the PEC. The limit is below the `MaxTransfer` of
/// `iface_with`, so that a test can make the bus limit the smaller one.
const MOCK_MAX_WRITE_PAYLOAD: usize = MOCK_MAX_WRITE_LENGTH - size_of::<WriteHeader>() - PEC_SIZE;

const _: () = assert!(
    (MOCK_MAX_WRITE_PAYLOAD as u64) < MAX_TRANSFER_ENTRIES as u64 * FIFO_ENTRY_BYTES,
    "the mock bus limit has to be below MaxTransfer"
);

/// The max write length of the mock bus, the minimum of OCP Recovery 1.2.
const MOCK_MAX_WRITE_LENGTH: usize = MIN_MAX_WRITE_LENGTH;

fn address() -> TargetAddress {
    TargetAddress::new(ADDRESS).unwrap()
}

/// CRC-8, polynomial 0x07, seed 0, written bitwise so that a test does not
/// check `SoftwarePec` against itself.
fn crc8(bytes: &[u8]) -> u8 {
    let mut crc = 0u8;
    for &byte in bytes {
        crc ^= byte;
        for _ in 0..u8::BITS {
            crc = if crc & 0x80 != 0 {
                (crc << 1) ^ 0x07
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// A frame whose PEC covers `address_byte` and then `body`.
fn frame_with_pec(address_byte: u8, body: &[u8]) -> Vec<u8> {
    let mut covered = vec![address_byte];
    covered.extend_from_slice(body);
    let mut frame = body.to_vec();
    frame.push(crc8(&covered));
    frame
}

fn read_select_frame(command: RecoveryCommand) -> Vec<u8> {
    frame_with_pec(address().write_byte(), &[command as u8])
}

/// A write frame whose length field says `declared_length`.
fn write_frame_declaring(
    command: RecoveryCommand,
    declared_length: u16,
    payload: &[u8],
) -> Vec<u8> {
    let header = WriteHeader {
        command: command as u8,
        length: U16::new(declared_length),
    };
    let mut body = header.as_bytes().to_vec();
    body.extend_from_slice(payload);
    frame_with_pec(address().write_byte(), &body)
}

fn write_frame(command: RecoveryCommand, payload: &[u8]) -> Vec<u8> {
    write_frame_declaring(command, u16::try_from(payload.len()).unwrap(), payload)
}

/// A bus call that the mock recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
enum BusCall {
    Staged(Vec<u8>),
    Discarded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MockBusError {
    Stage,
    Discard,
}

#[derive(Default)]
struct MockBus {
    calls: Vec<BusCall>,
    stage_fails: bool,
    discard_fails: bool,
}

impl MockBus {
    fn staged(&self) -> Vec<&[u8]> {
        self.calls
            .iter()
            .filter_map(|call| match call {
                BusCall::Staged(frame) => Some(frame.as_slice()),
                BusCall::Discarded => None,
            })
            .collect()
    }
}

impl I3cTargetBus for MockBus {
    type Error = MockBusError;
    const MAX_WRITE_LENGTH: usize = MOCK_MAX_WRITE_LENGTH;

    fn stage_private_read(&mut self, frame: &[u8]) -> Result<(), MockBusError> {
        if self.stage_fails {
            return Err(MockBusError::Stage);
        }
        self.calls.push(BusCall::Staged(frame.to_vec()));
        Ok(())
    }

    fn discard_staged_private_read(&mut self) -> Result<(), MockBusError> {
        if self.discard_fails {
            return Err(MockBusError::Discard);
        }
        self.calls.push(BusCall::Discarded);
        Ok(())
    }
}

/// An interface in `RecoveryModeReady` that advertises `capabilities` and
/// reports no component memory space.
fn iface_with(capabilities: Capabilities) -> RecoveryInterface {
    const DEVICE_ID: &[u8; 24] = b"ABCDEFGHIJKLMNOPQRSTUVWX";
    iface_with_device_id(capabilities, DEVICE_ID)
}

/// Like `iface_with`, with a `DEVICE_ID` response of the caller.
fn iface_with_device_id<const N: usize>(
    capabilities: Capabilities,
    device_id: &'static [u8; N],
) -> RecoveryInterface {
    let prot_cap = ProtCap::new(
        capabilities,
        0,
        MaxResponseTime { exponent: 0 },
        HeartbeatPeriod::NOT_SUPPORTED,
    );
    let max_transfer = FifoEntries::new(MAX_TRANSFER_ENTRIES);
    let fifo_status = IndirectFifoStatus::code_region(
        FifoSize {
            entries: FifoEntries::new(max_transfer.get() + IndirectFifoStatus::RESERVED_ENTRIES),
        },
        MaxTransfer {
            entries: max_transfer,
        },
    )
    .expect("the sizes are a valid code region");
    let mut iface = RecoveryInterface::new(prot_cap, device_id, fifo_status);
    iface.set_device_state(ReportedState::RecoveryModeReady(REASON));
    iface
}

fn fifo_iface() -> RecoveryInterface {
    iface_with(Capabilities::PUSH_C_IMAGE | Capabilities::FIFO_CMS)
}

fn serve(
    iface: &mut RecoveryInterface,
    sink: &mut Staging,
    bus: &mut MockBus,
    frame: &[u8],
) -> Result<FrameOutcome, MockBusError> {
    serve_private_write(iface, sink, bus, &SoftwarePec, address(), frame)
}

/// Reads the protocol error through `dispatch`, which clears the protocol
/// error byte.
fn protocol_error(iface: &mut RecoveryInterface, sink: &mut Staging) -> ProtocolError {
    let mut resp = [0u8; DeviceStatus::SIZE];
    let len = dispatch(
        iface,
        sink,
        RecoveryCommand::DeviceStatus as u8,
        None,
        &mut resp,
        Transport::Smbus,
    );
    DeviceStatus::parse(&resp[..len])
        .unwrap()
        .take_protocol_error()
}

fn staged_image(sink: &Staging) -> Vec<u8> {
    let mut bytes = vec![0u8; sink.staged_len()];
    sink.read_at(0, &mut bytes).unwrap();
    bytes
}

/// Announces an image of `entries` FIFO entries through `INDIRECT_FIFO_CTRL`.
fn announce_image_of(
    iface: &mut RecoveryInterface,
    sink: &mut Staging,
    bus: &mut MockBus,
    entries: u32,
) {
    let announce = IndirectFifoCtrl::agent_write(
        ComponentMemorySpace::new(0),
        FifoReset::Reset,
        FifoEntries::new(entries),
    );
    let frame = write_frame(RecoveryCommand::IndirectFifoCtrl, &announce);
    assert_eq!(
        serve(iface, sink, bus, &frame),
        Ok(FrameOutcome::WritePassedToDispatch)
    );
}

/// Announces an image of `ANNOUNCED_ENTRIES` entries.
fn announce_image(iface: &mut RecoveryInterface, sink: &mut Staging, bus: &mut MockBus) {
    announce_image_of(iface, sink, bus, ANNOUNCED_ENTRIES);
}

/// The protocol error of the `DEVICE_STATUS` payload in a staged response
/// frame. The staged bytes hold the value from before `dispatch` cleared the
/// protocol error byte, and the helper does not call `dispatch`.
fn staged_protocol_error(staged: &[u8]) -> ProtocolError {
    let payload = &staged[size_of::<ReadResponseHeader>()..staged.len() - PEC_SIZE];
    DeviceStatus::parse(payload).unwrap().take_protocol_error()
}

#[test]
fn the_test_helper_builds_a_prot_cap_read_select_with_the_pec_of_the_write_address_byte() {
    assert_eq!(read_select_frame(RecoveryCommand::ProtCap), [0x22, 0xa2]);
}

#[test]
fn the_test_helper_builds_a_device_status_read_select_with_the_pec_of_the_write_address_byte() {
    assert_eq!(
        read_select_frame(RecoveryCommand::DeviceStatus),
        [0x24, 0xb0]
    );
}

#[test]
fn the_test_helper_builds_a_recovery_ctrl_write_with_the_pec_over_the_address_byte_and_every_frame_byte(
) {
    let frame = write_frame(RecoveryCommand::RecoveryCtrl, &[0x00, 0x01, 0x0f]);
    assert_eq!(frame, [0x26, 0x03, 0x00, 0x00, 0x01, 0x0f, 0x0d]);
}

#[test]
fn a_device_status_read_select_of_the_pinned_bytes_stages_a_response() {
    let (mut iface, mut sink, mut bus) = (fifo_iface(), Staging::new(), MockBus::default());

    let served = serve(&mut iface, &mut sink, &mut bus, &[0x24, 0xb0]);

    assert_eq!(
        served,
        Ok(FrameOutcome::ReadStaged {
            payload_len: DeviceStatus::SIZE
        })
    );
    assert_eq!(bus.staged().len(), 1);
}

#[test]
fn a_prot_cap_read_select_stages_the_response_with_the_pec_of_the_read_address_byte() {
    let (mut iface, mut sink, mut bus) = (
        iface_with(Capabilities::empty()),
        Staging::new(),
        MockBus::default(),
    );

    let served = serve(&mut iface, &mut sink, &mut bus, &[0x22, 0xa2]);

    assert_eq!(served, Ok(FrameOutcome::ReadStaged { payload_len: 15 }));
    let expected = [
        0x0f, 0x00, b'O', b'C', b'P', b' ', b'R', b'E', b'C', b'V', 0x01, 0x01, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x7b,
    ];
    assert_eq!(
        bus.calls,
        [BusCall::Discarded, BusCall::Staged(expected.to_vec())]
    );
}

#[test]
fn serve_private_write_passes_a_recovery_ctrl_write_frame_to_dispatch_which_stores_the_activation()
{
    let (mut iface, mut sink, mut bus) = (
        iface_with(Capabilities::empty()),
        Staging::new(),
        MockBus::default(),
    );
    let frame = [0x26, 0x03, 0x00, 0x00, 0x01, 0x0f, 0x0d];

    assert_eq!(
        serve(&mut iface, &mut sink, &mut bus, &frame),
        Ok(FrameOutcome::WritePassedToDispatch)
    );

    assert!(iface.take_activation().is_some());
    assert_eq!(
        iface.recovery_ctrl().activation(),
        RecoveryImageActivation::DoNotActivate
    );
    assert_eq!(
        protocol_error(&mut iface, &mut sink),
        ProtocolError::NoError
    );
}

#[test]
fn a_recovery_ctrl_write_frame_with_the_pec_that_leaves_out_the_address_byte_sets_the_crc_error() {
    let (mut iface, mut sink, mut bus) = (
        iface_with(Capabilities::empty()),
        Staging::new(),
        MockBus::default(),
    );
    // The PEC of the frame bytes alone is 0x53.
    let frame = [0x26, 0x03, 0x00, 0x00, 0x01, 0x0f, 0x53];

    assert_eq!(
        serve(&mut iface, &mut sink, &mut bus, &frame),
        Ok(FrameOutcome::Discarded(DiscardCause::PecMismatch))
    );

    assert!(iface.take_activation().is_none());
    assert_eq!(
        protocol_error(&mut iface, &mut sink),
        ProtocolError::CrcError
    );
}

#[test]
fn an_indirect_fifo_data_write_frame_stores_the_payload_in_the_sink() {
    let (mut iface, mut sink, mut bus) = (fifo_iface(), Staging::new(), MockBus::default());
    announce_image(&mut iface, &mut sink, &mut bus);
    let image = [0xde, 0xad, 0xbe, 0xef];

    let served = serve(
        &mut iface,
        &mut sink,
        &mut bus,
        &write_frame(RecoveryCommand::IndirectFifoData, &image),
    );

    assert_eq!(served, Ok(FrameOutcome::WritePassedToDispatch));
    assert_eq!(staged_image(&sink), image);
    assert_eq!(
        protocol_error(&mut iface, &mut sink),
        ProtocolError::NoError
    );
}

#[test]
fn frames_of_0_1_and_3_bytes_set_the_length_write_error_and_serve_nothing() {
    let frames: [&[u8]; 3] = [&[], &[0x26], &[0x26, 0x00, 0x00]];
    for frame in frames {
        let (mut iface, mut sink, mut bus) = (fifo_iface(), Staging::new(), MockBus::default());

        let served = serve(&mut iface, &mut sink, &mut bus, frame);

        assert_eq!(
            served,
            Ok(FrameOutcome::Discarded(DiscardCause::FrameLength))
        );
        assert_eq!(bus.calls, [BusCall::Discarded]);
        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::LengthWriteError
        );
    }
}

#[test]
fn a_length_field_larger_or_smaller_than_the_payload_sets_the_length_write_error_and_stores_no_byte(
) {
    let payload = [0xde, 0xad, 0xbe, 0xef];
    let length = u16::try_from(payload.len()).unwrap();
    for declared in [length + 1, length - 1] {
        let (mut iface, mut sink, mut bus) = (fifo_iface(), Staging::new(), MockBus::default());
        announce_image(&mut iface, &mut sink, &mut bus);
        // The PEC is correct for the bytes of the frame, so only the length
        // field is wrong.
        let frame = write_frame_declaring(RecoveryCommand::IndirectFifoData, declared, &payload);

        let served = serve(&mut iface, &mut sink, &mut bus, &frame);

        assert_eq!(
            served,
            Ok(FrameOutcome::Discarded(DiscardCause::LengthFieldMismatch))
        );
        assert_eq!(sink.staged_len(), 0);
        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::LengthWriteError
        );
    }
}

#[test]
fn a_wrong_pec_on_a_write_sets_the_crc_error_and_stores_no_byte() {
    let (mut iface, mut sink, mut bus) = (fifo_iface(), Staging::new(), MockBus::default());
    announce_image(&mut iface, &mut sink, &mut bus);
    let mut frame = write_frame(RecoveryCommand::IndirectFifoData, &[1, 2, 3, 4]);
    *frame.last_mut().unwrap() ^= 0x01;

    let served = serve(&mut iface, &mut sink, &mut bus, &frame);

    assert_eq!(
        served,
        Ok(FrameOutcome::Discarded(DiscardCause::PecMismatch))
    );
    assert_eq!(sink.staged_len(), 0);
    assert_eq!(
        protocol_error(&mut iface, &mut sink),
        ProtocolError::CrcError
    );
}

#[test]
fn the_length_field_check_comes_before_the_pec_check() {
    let (mut iface, mut sink, mut bus) = (fifo_iface(), Staging::new(), MockBus::default());
    // The length field says 9 bytes and 4 arrive, and the PEC is wrong too.
    let mut frame = write_frame_declaring(RecoveryCommand::IndirectFifoData, 9, &[1, 2, 3, 4]);
    *frame.last_mut().unwrap() ^= 0x01;

    let served = serve(&mut iface, &mut sink, &mut bus, &frame);

    assert_eq!(
        served,
        Ok(FrameOutcome::Discarded(DiscardCause::LengthFieldMismatch))
    );
    assert_eq!(
        protocol_error(&mut iface, &mut sink),
        ProtocolError::LengthWriteError
    );
}

#[test]
fn a_wrong_pec_on_a_write_of_a_wrong_register_size_sets_the_crc_error() {
    let (mut iface, mut sink, mut bus) = (fifo_iface(), Staging::new(), MockBus::default());
    // `RECOVERY_CTRL` takes 3 bytes, so `dispatch` would refuse 2 bytes. The
    // byte count equals the length field and the PEC is wrong.
    let mut frame = write_frame(RecoveryCommand::RecoveryCtrl, &[0x00, 0x01]);
    *frame.last_mut().unwrap() ^= 0x01;

    let served = serve(&mut iface, &mut sink, &mut bus, &frame);

    assert_eq!(
        served,
        Ok(FrameOutcome::Discarded(DiscardCause::PecMismatch))
    );
    assert_eq!(
        protocol_error(&mut iface, &mut sink),
        ProtocolError::CrcError
    );
}

#[test]
fn a_write_frame_of_4_bytes_with_a_length_field_of_0_passes_to_dispatch_which_sets_the_length_write_error(
) {
    let (mut iface, mut sink, mut bus) = (fifo_iface(), Staging::new(), MockBus::default());
    let frame = write_frame(RecoveryCommand::IndirectFifoData, &[]);
    assert_eq!(frame.len(), size_of::<WriteHeader>() + PEC_SIZE);

    let served = serve(&mut iface, &mut sink, &mut bus, &frame);

    // `dispatch` refuses a write of 0 bytes to `INDIRECT_FIFO_DATA`, which
    // takes at least 1 byte, and sets the length write error.
    assert_eq!(served, Ok(FrameOutcome::WritePassedToDispatch));
    assert_eq!(sink.staged_len(), 0);
    assert_eq!(
        protocol_error(&mut iface, &mut sink),
        ProtocolError::LengthWriteError
    );
}

#[test]
fn a_wrong_pec_on_a_read_select_sets_the_crc_error_stages_nothing_and_discards_the_earlier_response(
) {
    let (mut iface, mut sink, mut bus) = (fifo_iface(), Staging::new(), MockBus::default());
    let first = serve(
        &mut iface,
        &mut sink,
        &mut bus,
        &read_select_frame(RecoveryCommand::ProtCap),
    );
    assert!(matches!(first, Ok(FrameOutcome::ReadStaged { .. })));
    let mut frame = read_select_frame(RecoveryCommand::ProtCap);
    *frame.last_mut().unwrap() ^= 0x01;

    let served = serve(&mut iface, &mut sink, &mut bus, &frame);

    assert_eq!(
        served,
        Ok(FrameOutcome::Discarded(DiscardCause::PecMismatch))
    );
    assert_eq!(bus.staged().len(), 1);
    assert_eq!(bus.calls.last(), Some(&BusCall::Discarded));
    assert_eq!(
        protocol_error(&mut iface, &mut sink),
        ProtocolError::CrcError
    );
}

#[test]
fn a_second_read_select_discards_the_response_of_the_first_before_staging() {
    let (mut iface, mut sink, mut bus) = (fifo_iface(), Staging::new(), MockBus::default());

    for command in [RecoveryCommand::ProtCap, RecoveryCommand::RecoveryStatus] {
        let served = serve(&mut iface, &mut sink, &mut bus, &read_select_frame(command));
        assert!(matches!(served, Ok(FrameOutcome::ReadStaged { .. })));
    }

    assert!(matches!(
        bus.calls.as_slice(),
        [
            BusCall::Discarded,
            BusCall::Staged(_),
            BusCall::Discarded,
            BusCall::Staged(_)
        ]
    ));
}

#[test]
fn a_write_discards_the_response_that_an_earlier_read_select_staged() {
    let (mut iface, mut sink, mut bus) = (fifo_iface(), Staging::new(), MockBus::default());
    serve(
        &mut iface,
        &mut sink,
        &mut bus,
        &read_select_frame(RecoveryCommand::ProtCap),
    )
    .unwrap();

    announce_image(&mut iface, &mut sink, &mut bus);

    assert_eq!(bus.calls.last(), Some(&BusCall::Discarded));
    assert_eq!(bus.staged().len(), 1);
}

#[test]
fn a_refused_read_stages_nothing_and_sets_the_error_dispatch_gives() {
    let (mut iface, mut sink, mut bus) = (fifo_iface(), Staging::new(), MockBus::default());

    let served = serve(
        &mut iface,
        &mut sink,
        &mut bus,
        &read_select_frame(RecoveryCommand::IndirectFifoData),
    );

    assert_eq!(served, Ok(FrameOutcome::ReadRefused));
    assert_eq!(bus.calls, [BusCall::Discarded]);
    assert_eq!(
        protocol_error(&mut iface, &mut sink),
        ProtocolError::UnsupportedCommand
    );
}

#[test]
fn a_device_status_read_select_clears_the_earlier_protocol_error_when_serve_private_write_stages_the_response(
) {
    let (mut iface, mut sink, mut bus) = (fifo_iface(), Staging::new(), MockBus::default());
    iface.set_length_write_error();

    let served = serve(
        &mut iface,
        &mut sink,
        &mut bus,
        &read_select_frame(RecoveryCommand::DeviceStatus),
    );

    assert!(matches!(served, Ok(FrameOutcome::ReadStaged { .. })));
    assert_eq!(
        staged_protocol_error(bus.staged()[0]),
        ProtocolError::LengthWriteError
    );
    assert_eq!(
        protocol_error(&mut iface, &mut sink),
        ProtocolError::NoError
    );
}

#[test]
fn serve_private_write_returns_the_bus_error_of_stage_private_read() {
    let (mut iface, mut sink) = (fifo_iface(), Staging::new());
    let mut bus = MockBus {
        stage_fails: true,
        ..MockBus::default()
    };

    let served = serve(
        &mut iface,
        &mut sink,
        &mut bus,
        &read_select_frame(RecoveryCommand::ProtCap),
    );

    assert_eq!(served, Err(MockBusError::Stage));
}

#[test]
fn serve_private_write_returns_the_bus_error_of_discard_staged_private_read_and_calls_no_dispatch()
{
    let (mut iface, mut sink) = (fifo_iface(), Staging::new());
    let mut bus = MockBus {
        discard_fails: true,
        ..MockBus::default()
    };
    let frame = write_frame(
        RecoveryCommand::IndirectFifoCtrl,
        &[0; IndirectFifoCtrl::SIZE],
    );

    let served = serve(&mut iface, &mut sink, &mut bus, &frame);

    assert_eq!(served, Err(MockBusError::Discard));
    assert!(bus.calls.is_empty());
    assert_eq!(
        protocol_error(&mut iface, &mut sink),
        ProtocolError::NoError
    );
}

#[test]
fn a_device_status_read_select_clears_the_earlier_protocol_error_although_the_staging_fails() {
    let (mut iface, mut sink) = (fifo_iface(), Staging::new());
    let mut bus = MockBus {
        stage_fails: true,
        ..MockBus::default()
    };
    iface.set_crc_error();

    let served = serve(
        &mut iface,
        &mut sink,
        &mut bus,
        &read_select_frame(RecoveryCommand::DeviceStatus),
    );

    assert_eq!(served, Err(MockBusError::Stage));
    assert_eq!(
        protocol_error(&mut iface, &mut sink),
        ProtocolError::NoError
    );
}

#[test]
fn the_second_of_2_device_status_read_selects_stages_no_error_after_the_first_cleared_the_protocol_error(
) {
    let (mut iface, mut sink, mut bus) = (fifo_iface(), Staging::new(), MockBus::default());
    iface.set_crc_error();

    for _ in 0..2 {
        let served = serve(
            &mut iface,
            &mut sink,
            &mut bus,
            &read_select_frame(RecoveryCommand::DeviceStatus),
        );
        assert!(matches!(served, Ok(FrameOutcome::ReadStaged { .. })));
    }

    let staged = bus.staged();
    assert_eq!(staged_protocol_error(staged[0]), ProtocolError::CrcError);
    assert_eq!(staged_protocol_error(staged[1]), ProtocolError::NoError);
}

#[test]
fn a_write_above_the_bus_limit_with_a_correct_pec_and_length_field_passes_to_dispatch_which_sets_the_length_write_error(
) {
    let (mut iface, mut sink, mut bus) = (fifo_iface(), Staging::new(), MockBus::default());
    // `MOCK_MAX_WRITE_PAYLOAD` is below `MaxTransfer`, so the bus limit binds.
    announce_image_of(&mut iface, &mut sink, &mut bus, MAX_TRANSFER_ENTRIES);
    let payload = [0xa5; MOCK_MAX_WRITE_PAYLOAD + 1];

    let served = serve(
        &mut iface,
        &mut sink,
        &mut bus,
        &write_frame(RecoveryCommand::IndirectFifoData, &payload),
    );

    assert_eq!(served, Ok(FrameOutcome::WritePassedToDispatch));
    assert_eq!(sink.staged_len(), 0);
    assert_eq!(
        protocol_error(&mut iface, &mut sink),
        ProtocolError::LengthWriteError
    );
}

#[test]
fn a_device_id_read_select_stages_the_largest_register_response() {
    static DEVICE_ID: [u8; MAX_REGISTER_RESPONSE] = [0x5a; MAX_REGISTER_RESPONSE];
    let (mut iface, mut sink, mut bus) = (
        iface_with_device_id(Capabilities::empty(), &DEVICE_ID),
        Staging::new(),
        MockBus::default(),
    );

    let served = serve(
        &mut iface,
        &mut sink,
        &mut bus,
        &read_select_frame(RecoveryCommand::DeviceId),
    );

    assert_eq!(
        served,
        Ok(FrameOutcome::ReadStaged {
            payload_len: MAX_REGISTER_RESPONSE
        })
    );
    let staged = bus.staged()[0];
    assert_eq!(staged.len(), MAX_READ_RESPONSE_FRAME);
    let (covered, pec) = staged.split_at(staged.len() - PEC_SIZE);
    let mut with_address = vec![address().read_byte()];
    with_address.extend_from_slice(covered);
    assert_eq!(pec, [crc8(&with_address)]);
    assert_eq!(&staged[..size_of::<ReadResponseHeader>()], [0xff, 0x00]);
}
