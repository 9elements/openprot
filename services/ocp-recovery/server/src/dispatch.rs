// Licensed under the Apache-2.0 license
// SPDX-License-Identifier: Apache-2.0

//! The dispatch that answers 1 access of the Recovery Agent.

use openprot_ocp_recovery_api::command::{RecoveryCommand, Scope, Transport};
use openprot_ocp_recovery_api::error::WireError;
use openprot_ocp_recovery_api::regs::{
    Capabilities, DeviceReset, DeviceState, ForcedRecovery, ImageSelection, IndirectFifoCtrl,
    ProtocolError, RecoveryCtrl, ResetControl,
};
use zerocopy::IntoBytes;

use crate::registers::RecoveryInterface;
use crate::staging::{FifoSink, StagingError};

/// Why `dispatch` refuses an access, and the [`ProtocolError`] that `dispatch`
/// sets for each refusal.
///
/// The api crate refuses what the command table and the field types decide
/// ([`WireError`]). The other variants cover the refusals that depend on the
/// state of the eRoT or on the sink.
enum Refusal {
    /// The command table or a field type refuses the access. The api crate
    /// converts the error with `From<WireError> for ProtocolError`.
    Wire(WireError),
    /// A field holds a value that the eRoT does not support, so `dispatch`
    /// sets the unsupported parameter error: an image size above the capacity
    /// of the sink, a reset or forced recovery value whose `PROT_CAP` bit
    /// reads 0, and the image selection `FromDevice`.
    UnsupportedValue,
    /// A FIFO command arrived while `DEVICE_STATUS` reads a state other than
    /// `RecoveryModeReady` or `RecoveryPending`.
    FifoCommandOutsideRecovery,
    /// A `DEVICE_RESET` write with a supported reset value arrived while
    /// `DEVICE_STATUS` reads `Healthy` or `RunningRecoveryImage`.
    ResetWhileRunning,
    /// An `INDIRECT_FIFO_DATA` write would run past the announced image size.
    PastAnnouncedSize,
    /// An `INDIRECT_FIFO_DATA` write is larger than the FIFO Space Remaining
    /// that `INDIRECT_FIFO_STATUS` reports.
    AboveFifoSpaceRemaining,
    /// An `INDIRECT_FIFO_DATA` write arrived before an `INDIRECT_FIFO_CTRL`
    /// write announced an image size.
    NoImageAnnounced,
    /// The sink could not discard the staged image for an
    /// `INDIRECT_FIFO_CTRL` write that starts a new image.
    SinkCannotRestart,
    /// The `resp` buffer of the transport server is shorter than the
    /// register the Recovery Agent reads.
    ResponseBufferTooSmall,
}

impl From<WireError> for Refusal {
    fn from(error: WireError) -> Self {
        Self::Wire(error)
    }
}

impl From<StagingError> for Refusal {
    fn from(error: StagingError) -> Self {
        match error {
            StagingError::ImageTooLarge => Self::UnsupportedValue,
            StagingError::PastAnnouncedSize => Self::PastAnnouncedSize,
            StagingError::NoImageAnnounced => Self::NoImageAnnounced,
            StagingError::CannotRestart => Self::SinkCannotRestart,
        }
    }
}

impl From<Refusal> for ProtocolError {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::Wire(error) => error.into(),
            Refusal::UnsupportedValue => Self::UnsupportedParameter,
            Refusal::FifoCommandOutsideRecovery
            | Refusal::ResetWhileRunning
            | Refusal::PastAnnouncedSize
            | Refusal::AboveFifoSpaceRemaining
            | Refusal::NoImageAnnounced
            | Refusal::SinkCannotRestart
            | Refusal::ResponseBufferTooSmall => Self::General,
        }
    }
}

/// Serves 1 access of the Recovery Agent.
///
/// `command_byte` is the command of the transaction. `write` carries the
/// payload of a write and is `None` for a read. `transport` sets the largest
/// payload of `INDIRECT_FIFO_DATA`. `dispatch` returns the number of bytes of
/// `resp` that a read filled, and 0 for a write and for a refused access.
///
/// `dispatch` serves a command only when `PROT_CAP` advertises the capability
/// behind the command. The spec marks a command that needs an active recovery
/// interface with scope R. `dispatch` treats the recovery interface as active
/// while byte 0 of `DEVICE_STATUS` holds a state other than status pending,
/// and serves a command with [`Scope::InterfaceActive`] only in such a state.
/// In the states `RecoveryModeReady` and `RecoveryPending` only, `dispatch`
/// serves the FIFO commands. The spec gives the FIFO commands scope R as well,
/// like `HW_STATUS` and the indirect memory window, so the refusal of a FIFO
/// command in another state is stricter than the spec. Outside recovery mode
/// the FIFO registers keep the image size, the indices and the staged bytes of
/// an earlier push, so a read would return stale values, and a write would
/// stage bytes for an activation that the Recovery Agent cannot request.
///
/// A refused access changes no register except the protocol error byte, which
/// is byte 1 of `DEVICE_STATUS`. `dispatch` sets the [`ProtocolError`] of the
/// refusal in byte 1, and a second refusal before the next `DEVICE_STATUS`
/// read replaces the error. The `DEVICE_STATUS` read serves the stored
/// protocol error, then clears the protocol error byte. For a `DEVICE_STATUS`
/// read into a `resp` shorter than the register, `dispatch` fills no byte and
/// sets the general error, which replaces the earlier error, so the next full
/// read serves the general error.
///
/// An accepted `RECOVERY_CTRL` or `DEVICE_RESET` write sets the register, and
/// the recovery flow reads the command with
/// [`RecoveryInterface::take_activation`] and
/// [`RecoveryInterface::take_reset_request`]. `dispatch` stores an accepted
/// `RECOVERY_CTRL` write in every state, `Healthy` included, because
/// `RECOVERY_CTRL` has no scope limit. The activation byte of an `Activate`
/// write stays set until the recovery flow calls `take_activation`.
///
/// An `INDIRECT_FIFO_CTRL` write without the reset bit stores the new
/// component memory space and image size, and the sink keeps the size of the
/// earlier `begin_image`. `dispatch` refuses an `INDIRECT_FIFO_DATA` write
/// larger than the FIFO Space Remaining. An `INDIRECT_FIFO_DATA` write whose
/// length is not a multiple of [`FIFO_ENTRY_BYTES`] stages every byte, and the
/// indices advance by the length rounded up to the next entry.
///
/// [`FIFO_ENTRY_BYTES`]: openprot_ocp_recovery_api::regs::FIFO_ENTRY_BYTES
pub fn dispatch<S: FifoSink>(
    iface: &mut RecoveryInterface,
    sink: &mut S,
    command_byte: u8,
    write: Option<&[u8]>,
    resp: &mut [u8],
    transport: Transport,
) -> usize {
    match serve(iface, sink, command_byte, write, resp, transport) {
        Ok(len) => len,
        Err(refusal) => {
            iface.device_status_mut().set_protocol_error(refusal.into());
            0
        }
    }
}

/// `serve` returns the `Refusal` and writes no protocol error. `dispatch`
/// converts the `Refusal` and sets the protocol error byte.
fn serve<S: FifoSink>(
    iface: &mut RecoveryInterface,
    sink: &mut S,
    command_byte: u8,
    write: Option<&[u8]>,
    resp: &mut [u8],
    transport: Transport,
) -> Result<usize, Refusal> {
    let command = RecoveryCommand::try_from(command_byte)?;
    check_scope(iface, command)?;
    match write {
        None => serve_read(iface, command, resp),
        Some(bytes) => serve_write(iface, sink, command, bytes, transport).map(|()| 0),
    }
}

/// Outside `RecoveryModeReady` and `RecoveryPending` the FIFO registers hold
/// the values of an earlier push, so `dispatch` serves the FIFO commands only
/// in `RecoveryModeReady` and `RecoveryPending`.
const fn fifo_served(state: DeviceState) -> bool {
    // The match names every state and has no `_` arm, so a patch that adds a
    // state does not build until the match names the state.
    match state {
        DeviceState::RecoveryModeReady | DeviceState::RecoveryPending => true,
        DeviceState::StatusPending
        | DeviceState::Healthy
        | DeviceState::DeviceError
        | DeviceState::RunningRecoveryImage
        | DeviceState::BootFailure
        | DeviceState::FatalError => false,
    }
}

/// The capability check runs before the state checks, so `dispatch` sets the
/// unsupported command error in every state for a command that `PROT_CAP` does
/// not advertise.
fn check_scope(iface: &RecoveryInterface, command: RecoveryCommand) -> Result<(), Refusal> {
    let capability = command.required_capability();
    if let Some(bit) = capability
        && !iface.prot_cap().advertises(bit)
    {
        return Err(WireError::UnknownCommand(command as u8).into());
    }
    let state = iface.device_state();
    let is_fifo_command = capability == Some(Capabilities::FIFO_CMS);
    if is_fifo_command && !fifo_served(state) {
        return Err(Refusal::FifoCommandOutsideRecovery);
    }
    match command.scope() {
        Scope::Always => Ok(()),
        Scope::InterfaceActive if state.interface_active() => Ok(()),
        Scope::InterfaceActive => Err(WireError::NotServedInState(command).into()),
    }
}

/// After the copy into `resp`, a `DEVICE_STATUS` read clears the protocol
/// error byte, so each later read serves no error until `dispatch` sets the
/// protocol error of a refusal or the transport server calls
/// `set_crc_error` or `set_length_write_error`.
fn serve_read(
    iface: &mut RecoveryInterface,
    command: RecoveryCommand,
    resp: &mut [u8],
) -> Result<usize, Refusal> {
    match command {
        RecoveryCommand::ProtCap => copy(iface.prot_cap().as_bytes(), resp),
        RecoveryCommand::DeviceId => copy(iface.device_id(), resp),
        RecoveryCommand::DeviceStatus => {
            let status = iface.device_status_mut();
            let len = copy(status.as_bytes(), resp)?;
            status.take_protocol_error();
            Ok(len)
        }
        RecoveryCommand::DeviceReset => copy(iface.device_reset().as_bytes(), resp),
        RecoveryCommand::RecoveryCtrl => copy(iface.recovery_ctrl().as_bytes(), resp),
        RecoveryCommand::RecoveryStatus => copy(iface.recovery_status().as_bytes(), resp),
        RecoveryCommand::HwStatus => copy(iface.hw_status().as_bytes(), resp),
        RecoveryCommand::IndirectFifoCtrl => copy(iface.fifo_ctrl().as_bytes(), resp),
        RecoveryCommand::IndirectFifoStatus => copy(iface.fifo_status().as_bytes(), resp),
        // The eRoT serves no indirect memory window and no vendor command.
        // `INDIRECT_FIFO_DATA` is the write aperture of the FIFO code region.
        // The `IndirectFifoStatus` doc in the api crate calls the code region
        // write-only, so no register backs a read, although the command table
        // of the api crate marks the command `ReadWrite`. `PROT_CAP`
        // advertises what exists, and a Recovery Agent that sends the read
        // anyway reads the unsupported-command error from `DEVICE_STATUS`.
        RecoveryCommand::IndirectCtrl
        | RecoveryCommand::IndirectStatus
        | RecoveryCommand::IndirectData
        | RecoveryCommand::Vendor
        | RecoveryCommand::IndirectFifoData => Err(WireError::UnknownCommand(command as u8).into()),
    }
}

/// A refused write changes no register.
fn serve_write<S: FifoSink>(
    iface: &mut RecoveryInterface,
    sink: &mut S,
    command: RecoveryCommand,
    bytes: &[u8],
    transport: Transport,
) -> Result<(), Refusal> {
    match command {
        RecoveryCommand::DeviceReset => {
            let sized = DeviceReset::from_wire(bytes)?;
            let mut reset = *iface.device_reset();
            reset.apply_agent_write(sized)?;
            check_device_reset(iface, &reset)?;
            *iface.device_reset_mut() = reset;
            Ok(())
        }
        RecoveryCommand::RecoveryCtrl => {
            let sized = RecoveryCtrl::from_wire(bytes)?;
            let mut ctrl = *iface.recovery_ctrl();
            ctrl.apply_agent_write(sized)?;
            if ctrl.image_selection() == ImageSelection::FromDevice {
                return Err(Refusal::UnsupportedValue);
            }
            *iface.recovery_ctrl_mut() = ctrl;
            Ok(())
        }
        RecoveryCommand::IndirectFifoCtrl => {
            let sized = IndirectFifoCtrl::from_wire(bytes)?;
            // The write goes to a copy, because `begin_image` can refuse the
            // image size and a refused write changes no register.
            let mut ctrl = *iface.fifo_ctrl();
            ctrl.apply_agent_write(sized)?;
            if ctrl.reset_requested() {
                sink.begin_image(ctrl.image_size().bytes())?;
                // OCP Recovery 1.2 marks the reset byte Write 1, Device
                // Clears, so the eRoT clears the reset byte after the reset
                // ran. The eRoT also zeroes the indices, so
                // `INDIRECT_FIFO_STATUS` reports an empty FIFO.
                ctrl.clear_reset();
                iface.fifo_status_mut().reset_indices();
            }
            *iface.fifo_ctrl_mut() = ctrl;
            Ok(())
        }
        RecoveryCommand::IndirectFifoData => {
            command.check_write(bytes.len(), transport)?;
            // The sink takes each chunk inside `append`, so the FIFO is empty
            // before each write and the FIFO Space Remaining equals the
            // usable capacity of the FIFO.
            if bytes.len() as u64 > iface.fifo_status().space_remaining_bytes() {
                return Err(Refusal::AboveFifoSpaceRemaining);
            }
            sink.append(bytes)?;
            iface.fifo_status_mut().advance_indices(bytes.len() as u64);
            Ok(())
        }
        // The spec lets the Recovery Agent write these commands. The eRoT
        // serves no indirect memory window and no vendor command.
        RecoveryCommand::IndirectCtrl | RecoveryCommand::IndirectData | RecoveryCommand::Vendor => {
            Err(WireError::UnknownCommand(command as u8).into())
        }
        // Read-only commands, for which `check_write` returns the refusal.
        RecoveryCommand::ProtCap
        | RecoveryCommand::DeviceId
        | RecoveryCommand::DeviceStatus
        | RecoveryCommand::RecoveryStatus
        | RecoveryCommand::HwStatus
        | RecoveryCommand::IndirectStatus
        | RecoveryCommand::IndirectFifoStatus => Ok(command.check_write(bytes.len(), transport)?),
    }
}

/// Refuses a `DEVICE_RESET` write that the eRoT does not support, or that
/// requests a reset while `DEVICE_STATUS` reads `Healthy` or
/// `RunningRecoveryImage`.
///
/// The check of the values comes first and holds in every state: a reset
/// value or a forced-recovery value whose `PROT_CAP` bit reads 0 is an
/// unsupported parameter. The state comes second. While `DEVICE_STATUS` reads
/// `Healthy` or `RunningRecoveryImage`, the eRoT refuses a supported reset
/// value, because the transport does not authenticate the Recovery Agent, so
/// any sender on the transport could reset an eRoT that runs an image.
/// `dispatch` stores a write with `ResetControl::NoReset` in these states,
/// because the write requests no reset.
fn check_device_reset(iface: &RecoveryInterface, reset: &DeviceReset) -> Result<(), Refusal> {
    let reset_bit = match reset.reset_control() {
        ResetControl::NoReset => None,
        ResetControl::ResetDevice => Some(Capabilities::DEVICE_RESET),
        ResetControl::ResetManagement => Some(Capabilities::MGMT_RESET),
    };
    let forced_bit = match reset.forced_recovery() {
        ForcedRecovery::NoForcedRecovery => None,
        ForcedRecovery::FlashlessBoot => Some(Capabilities::FLASHLESS_BOOT),
        ForcedRecovery::RecoveryMode => Some(Capabilities::FORCED_RECOVERY),
    };
    let unsupported = [reset_bit, forced_bit]
        .into_iter()
        .flatten()
        .any(|bit| !iface.prot_cap().advertises(bit));
    if unsupported {
        return Err(Refusal::UnsupportedValue);
    }
    let runs_image = matches!(
        iface.device_state(),
        DeviceState::Healthy | DeviceState::RunningRecoveryImage
    );
    if reset_bit.is_some() && runs_image {
        return Err(Refusal::ResetWhileRunning);
    }
    Ok(())
}

/// Copies `src` into the start of `resp` and returns the length.
///
/// `copy` returns [`Refusal::ResponseBufferTooSmall`] for a `resp` shorter
/// than `src`, because the api crate has no error for a response buffer that
/// is too small, and the transport server sized the buffer.
fn copy(src: &[u8], resp: &mut [u8]) -> Result<usize, Refusal> {
    let dst = resp
        .get_mut(..src.len())
        .ok_or(Refusal::ResponseBufferTooSmall)?;
    dst.copy_from_slice(src);
    Ok(src.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registers::ActivationRequest;
    use crate::staging::RamStaging;
    use openprot_ocp_recovery_api::regs::{
        ComponentMemorySpace, DeviceStatus, FifoEntries, FifoReset, FifoSize, HeartbeatPeriod,
        HwStatus, ImageIndex, IndirectFifoStatus, InterfaceControl, MaxResponseTime, MaxTransfer,
        ProtCap, ReasonCode, RecoveryImageActivation, RecoveryReason, RecoveryRegister,
        RecoveryState, ReportedState, FIFO_ENTRY_BYTES,
    };
    use openprot_ocp_recovery_api::SMBUS_MAX_DATA_PAYLOAD;

    /// A `DEVICE_ID` of distinct non-zero bytes, so a missing or shifted copy
    /// in the response differs from the zeroed `resp`.
    const DEVICE_ID: &[u8; 24] = b"ABCDEFGHIJKLMNOPQRSTUVWX";

    /// Capacity of the staging memory in the tests.
    const STAGING_CAPACITY: usize = 0x100;

    /// The largest `INDIRECT_FIFO_DATA` payload of 1 SMBus access, in
    /// entries.
    const MAX_TRANSFER: FifoEntries =
        FifoEntries::new((SMBUS_MAX_DATA_PAYLOAD as u64 / FIFO_ENTRY_BYTES) as u32);

    /// The number of component memory spaces `PROT_CAP` reports.
    const CMS_COUNT: u8 = 1;

    /// An arbitrary component memory space.
    const IMAGE_CMS: ComponentMemorySpace = ComponentMemorySpace::new(0x5a);

    /// A component memory space that differs from `IMAGE_CMS`.
    const OTHER_CMS: ComponentMemorySpace = ComponentMemorySpace::new(0x3c);

    /// The command byte just below `PROT_CAP`, the first command of the
    /// command set, so the byte names no command.
    const BYTE_BELOW_FIRST_COMMAND: u8 = RecoveryCommand::ProtCap as u8 - 1;

    /// The `PROT_CAP` bits of the default test interface.
    const FIFO_CAPABILITIES: Capabilities = Capabilities::IDENTIFICATION
        .union(Capabilities::PUSH_C_IMAGE)
        .union(Capabilities::FIFO_CMS);

    /// The `PROT_CAP` bits that `DEVICE_RESET` checks, all advertised.
    const RESET_CAPABILITIES: Capabilities = Capabilities::IDENTIFICATION
        .union(Capabilities::DEVICE_RESET)
        .union(Capabilities::MGMT_RESET)
        .union(Capabilities::FORCED_RECOVERY)
        .union(Capabilities::FLASHLESS_BOOT);

    /// The first image, which `ImageIndex` has no name for.
    fn first_image() -> ImageIndex {
        ImageIndex::new(0).expect("the image index 0 fits the field")
    }

    const REASON: ReasonCode = ReasonCode::spec(RecoveryReason::FlashlessStreamingBoot);

    type Staging = RamStaging<STAGING_CAPACITY>;

    /// A sink that cannot discard the staged image, so `begin_image` always
    /// returns [`StagingError::CannotRestart`].
    struct StuckSink;

    impl FifoSink for StuckSink {
        fn begin_image(&mut self, _size_bytes: u64) -> Result<(), StagingError> {
            Err(StagingError::CannotRestart)
        }

        fn append(&mut self, _bytes: &[u8]) -> Result<(), StagingError> {
            Ok(())
        }
    }

    fn prot_cap(capabilities: Capabilities) -> ProtCap {
        ProtCap::new(
            capabilities,
            CMS_COUNT,
            MaxResponseTime { exponent: 0 },
            HeartbeatPeriod::NOT_SUPPORTED,
        )
    }

    /// An interface whose FIFO holds `max_transfer` entries plus the
    /// `RESERVED_ENTRIES` the FIFO keeps free.
    fn iface_with_fifo(capabilities: Capabilities, max_transfer: FifoEntries) -> RecoveryInterface {
        let fifo_size = FifoEntries::new(max_transfer.get() + IndirectFifoStatus::RESERVED_ENTRIES);
        let fifo_status = IndirectFifoStatus::code_region(
            FifoSize { entries: fifo_size },
            MaxTransfer {
                entries: max_transfer,
            },
        )
        .expect("the sizes are a valid code region");
        RecoveryInterface::new(prot_cap(capabilities), DEVICE_ID, fifo_status)
    }

    fn iface_with(capabilities: Capabilities) -> RecoveryInterface {
        iface_with_fifo(capabilities, MAX_TRANSFER)
    }

    fn iface() -> RecoveryInterface {
        iface_with(FIFO_CAPABILITIES)
    }

    /// An interface the board has put into recovery mode, with `capabilities`
    /// in `PROT_CAP`.
    fn recovery_mode_iface_with(capabilities: Capabilities) -> RecoveryInterface {
        let mut iface = iface_with(capabilities);
        iface.set_device_state(ReportedState::RecoveryModeReady(REASON));
        iface
    }

    /// An interface the board has put into recovery mode.
    fn recovery_mode_iface() -> RecoveryInterface {
        recovery_mode_iface_with(FIFO_CAPABILITIES)
    }

    /// An `INDIRECT_FIFO_CTRL` write that resets the FIFO and announces an
    /// image of `entries` entries.
    fn announce(entries: u32) -> [u8; IndirectFifoCtrl::SIZE] {
        IndirectFifoCtrl::agent_write(IMAGE_CMS, FifoReset::Reset, FifoEntries::new(entries))
    }

    /// The `INDIRECT_FIFO_CTRL` register as the Recovery Agent reads it.
    fn fifo_ctrl_bytes(iface: &RecoveryInterface) -> [u8; IndirectFifoCtrl::SIZE] {
        iface.fifo_ctrl().as_bytes().try_into().unwrap()
    }

    /// The `INDIRECT_FIFO_STATUS` register as the Recovery Agent reads it.
    fn fifo_status_bytes(iface: &RecoveryInterface) -> [u8; IndirectFifoStatus::SIZE] {
        iface.fifo_status().as_bytes().try_into().unwrap()
    }

    fn read<S: FifoSink>(
        iface: &mut RecoveryInterface,
        sink: &mut S,
        command: RecoveryCommand,
        resp: &mut [u8],
    ) -> usize {
        dispatch(iface, sink, command as u8, None, resp, Transport::Smbus)
    }

    fn write_on<S: FifoSink>(
        iface: &mut RecoveryInterface,
        sink: &mut S,
        command: RecoveryCommand,
        bytes: &[u8],
        transport: Transport,
    ) {
        let mut resp = [];
        let len = dispatch(
            iface,
            sink,
            command as u8,
            Some(bytes),
            &mut resp,
            transport,
        );
        assert_eq!(len, 0, "a write fills no byte of resp");
    }

    fn write<S: FifoSink>(
        iface: &mut RecoveryInterface,
        sink: &mut S,
        command: RecoveryCommand,
        bytes: &[u8],
    ) {
        write_on(iface, sink, command, bytes, Transport::Smbus);
    }

    /// Reads `DEVICE_STATUS`, which clears the protocol error byte, and
    /// returns the error the read served.
    fn protocol_error<S: FifoSink>(iface: &mut RecoveryInterface, sink: &mut S) -> ProtocolError {
        let mut resp = [0u8; DeviceStatus::SIZE];
        let len = read(iface, sink, RecoveryCommand::DeviceStatus, &mut resp);
        let mut status = DeviceStatus::parse(&resp[..len]).unwrap();
        status.take_protocol_error()
    }

    #[test]
    fn a_command_byte_below_prot_cap_sets_unsupported_command_and_the_device_status_read_clears_it()
    {
        let (mut iface, mut sink) = (iface(), Staging::new());
        // The refused read fills no byte, so `resp` can be empty.
        let mut resp = [];
        let len = dispatch(
            &mut iface,
            &mut sink,
            BYTE_BELOW_FIRST_COMMAND,
            None,
            &mut resp,
            Transport::Smbus,
        );
        assert_eq!(len, 0);
        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::UnsupportedCommand
        );
        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::NoError,
            "the first `DEVICE_STATUS` read clears the protocol error byte"
        );
    }

    #[test]
    fn a_second_refused_access_before_the_device_status_read_replaces_the_first_error_so_the_read_serves_the_second(
    ) {
        let (mut iface, mut sink) = (iface(), Staging::new());
        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::ProtCap,
            &[0u8; ProtCap::SIZE],
        );
        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::DeviceReset,
            &[0u8; DeviceReset::SIZE + 1],
        );
        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::LengthWriteError
        );
        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::NoError
        );
    }

    #[test]
    fn a_write_to_a_read_only_command_sets_unsupported_command() {
        let (mut iface, mut sink) = (iface(), Staging::new());
        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::ProtCap,
            &[0u8; ProtCap::SIZE],
        );
        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::UnsupportedCommand
        );
    }

    #[test]
    fn a_write_of_the_wrong_length_sets_length_write_error() {
        let (mut iface, mut sink) = (iface(), Staging::new());
        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::DeviceReset,
            &[0u8; DeviceReset::SIZE + 1],
        );
        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::LengthWriteError
        );
    }

    #[test]
    fn a_resp_shorter_than_prot_cap_fills_no_byte_and_the_next_device_status_read_serves_the_general_error(
    ) {
        let (mut iface, mut sink) = (iface(), Staging::new());
        let mut resp = [0u8; ProtCap::SIZE - 1];
        let len = read(&mut iface, &mut sink, RecoveryCommand::ProtCap, &mut resp);
        assert_eq!(len, 0);
        assert_eq!(resp, [0u8; ProtCap::SIZE - 1]);
        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::General
        );
    }

    #[test]
    fn the_recovery_agent_announces_the_image_pushes_it_and_writes_the_activation_to_recovery_ctrl()
    {
        let (mut iface, mut sink) = (iface(), Staging::new());
        iface.set_device_state(ReportedState::RecoveryModeReady(REASON));
        iface.set_recovery_status(RecoveryState::AwaitingImage, first_image());

        // The Recovery Agent reads PROT_CAP and finds the push capability.
        let mut resp = [0u8; SMBUS_MAX_DATA_PAYLOAD];
        let len = read(&mut iface, &mut sink, RecoveryCommand::ProtCap, &mut resp);
        let prot_cap = ProtCap::parse(&resp[..len]).unwrap();
        assert!(prot_cap.advertises(Capabilities::PUSH_C_IMAGE));

        // The Recovery Agent programs the FIFO: reset and 2 entries.
        const IMAGE_ENTRIES: u32 = 2;
        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::IndirectFifoCtrl,
            &announce(IMAGE_ENTRIES),
        );
        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::NoError
        );

        // The reset ran, so the eRoT cleared the reset byte.
        let len = read(
            &mut iface,
            &mut sink,
            RecoveryCommand::IndirectFifoCtrl,
            &mut resp,
        );
        let ctrl = IndirectFifoCtrl::parse(&resp[..len]).unwrap();
        assert!(!ctrl.reset_requested());
        assert_eq!(ctrl.image_size(), FifoEntries::new(IMAGE_ENTRIES));

        // The image arrives in 2 chunks and the indices follow.
        let chunk = [0u8; FIFO_ENTRY_BYTES as usize];
        for _ in 0..IMAGE_ENTRIES {
            write(
                &mut iface,
                &mut sink,
                RecoveryCommand::IndirectFifoData,
                &chunk,
            );
        }
        assert!(sink.is_complete());
        assert_eq!(iface.fifo_status().write_index(), IMAGE_ENTRIES);
        assert_eq!(iface.fifo_status().read_index(), IMAGE_ENTRIES);

        // The Recovery Agent writes the activation to RECOVERY_CTRL. The
        // recovery flow takes the request once, and the activation byte
        // reads back cleared.
        let activate = RecoveryCtrl::agent_write(
            IMAGE_CMS,
            ImageSelection::FromCms,
            RecoveryImageActivation::Activate,
        );
        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::RecoveryCtrl,
            &activate,
        );
        let request = iface.take_activation().expect("activation pending");
        assert_eq!(request.cms, IMAGE_CMS);
        assert_eq!(request.selection, ImageSelection::FromCms);
        assert!(iface.take_activation().is_none());
        let len = read(
            &mut iface,
            &mut sink,
            RecoveryCommand::RecoveryCtrl,
            &mut resp,
        );
        let cleared = RecoveryCtrl::agent_write(
            IMAGE_CMS,
            ImageSelection::FromCms,
            RecoveryImageActivation::DoNotActivate,
        );
        assert_eq!(resp[..len], cleared);
    }

    #[test]
    fn an_indirect_fifo_data_write_past_the_announced_size_sets_the_general_error_and_stages_no_byte(
    ) {
        let (mut iface, mut sink) = (recovery_mode_iface(), Staging::new());
        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::IndirectFifoCtrl,
            &announce(1),
        );

        let too_long = [0u8; FIFO_ENTRY_BYTES as usize + 1];
        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::IndirectFifoData,
            &too_long,
        );
        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::General
        );
        assert!(sink.staged_is_empty());
    }

    #[test]
    fn an_indirect_fifo_data_write_before_any_indirect_fifo_ctrl_announce_sets_the_general_error_and_stages_no_byte(
    ) {
        let (mut iface, mut sink) = (recovery_mode_iface(), Staging::new());
        let status_before = fifo_status_bytes(&iface);

        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::IndirectFifoData,
            &[0u8; FIFO_ENTRY_BYTES as usize],
        );
        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::General
        );
        assert!(sink.staged_is_empty());
        assert_eq!(fifo_status_bytes(&iface), status_before);
    }

    #[test]
    fn an_indirect_fifo_ctrl_announce_above_the_staging_capacity_sets_unsupported_parameter_and_stores_no_byte(
    ) {
        let (mut iface, mut sink) = (recovery_mode_iface(), Staging::new());
        let ctrl_before = fifo_ctrl_bytes(&iface);
        let above_capacity = (STAGING_CAPACITY as u64 / FIFO_ENTRY_BYTES) as u32 + 1;

        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::IndirectFifoCtrl,
            &announce(above_capacity),
        );
        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::UnsupportedParameter
        );
        assert_eq!(fifo_ctrl_bytes(&iface), ctrl_before);
    }

    #[test]
    fn an_indirect_fifo_ctrl_announce_that_the_sink_refuses_keeps_indirect_fifo_ctrl_and_indirect_fifo_status_as_they_were(
    ) {
        let (mut iface, mut sink) = (recovery_mode_iface(), Staging::new());
        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::IndirectFifoCtrl,
            &announce(2),
        );
        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::IndirectFifoData,
            &[0u8; FIFO_ENTRY_BYTES as usize],
        );
        let (ctrl_before, status_before) = (fifo_ctrl_bytes(&iface), fifo_status_bytes(&iface));
        let staged_before = sink.staged_len();
        // The write index moved to 1, so a zeroed index would show.
        assert_eq!(iface.fifo_status().write_index(), 1);

        let above_capacity = (STAGING_CAPACITY as u64 / FIFO_ENTRY_BYTES) as u32 + 1;
        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::IndirectFifoCtrl,
            &announce(above_capacity),
        );

        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::UnsupportedParameter
        );
        assert_eq!(fifo_ctrl_bytes(&iface), ctrl_before);
        assert_eq!(fifo_status_bytes(&iface), status_before);
        assert_eq!(sink.staged_len(), staged_before);
    }

    #[test]
    fn an_indirect_fifo_ctrl_write_without_the_reset_bit_stores_the_write_and_keeps_the_sink_and_indirect_fifo_status_as_they_were(
    ) {
        let (mut iface, mut sink) = (recovery_mode_iface(), Staging::new());
        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::IndirectFifoCtrl,
            &announce(2),
        );
        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::IndirectFifoData,
            &[0u8; FIFO_ENTRY_BYTES as usize],
        );
        let status_before = fifo_status_bytes(&iface);

        const NEW_SIZE: FifoEntries = FifoEntries::new(3);
        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::IndirectFifoCtrl,
            &IndirectFifoCtrl::agent_write(OTHER_CMS, FifoReset::Idle, NEW_SIZE),
        );

        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::NoError
        );
        // INDIRECT_FIFO_CTRL holds the write, and no reset ran, so the sink
        // keeps the pushed chunk and INDIRECT_FIFO_STATUS keeps the indices.
        assert_eq!(iface.fifo_ctrl().cms(), OTHER_CMS);
        assert!(!iface.fifo_ctrl().reset_requested());
        assert_eq!(iface.fifo_ctrl().image_size(), NEW_SIZE);
        assert_eq!(sink.staged_len(), FIFO_ENTRY_BYTES as usize);
        assert_eq!(fifo_status_bytes(&iface), status_before);
    }

    #[test]
    fn an_indirect_fifo_ctrl_write_sets_the_general_error_and_changes_no_register_when_the_sink_cannot_restart(
    ) {
        let (mut iface, mut sink) = (recovery_mode_iface(), StuckSink);
        let (ctrl_before, status_before) = (fifo_ctrl_bytes(&iface), fifo_status_bytes(&iface));

        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::IndirectFifoCtrl,
            &announce(1),
        );

        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::General
        );
        assert_eq!(fifo_ctrl_bytes(&iface), ctrl_before);
        assert_eq!(fifo_status_bytes(&iface), status_before);
    }

    #[test]
    fn an_indirect_fifo_data_write_above_the_smbus_cap_is_refused_on_smbus_and_staged_on_a_negotiated_transport(
    ) {
        const ABOVE_SMBUS_CAP: usize = SMBUS_MAX_DATA_PAYLOAD + 1;
        let announced = FifoEntries::from_bytes_rounded_up(ABOVE_SMBUS_CAP as u64).unwrap();
        // The FIFO and the max transfer size hold the payload, so only the
        // transport cap decides.
        let mut iface = iface_with_fifo(FIFO_CAPABILITIES, announced);
        iface.set_device_state(ReportedState::RecoveryModeReady(REASON));
        let mut sink = Staging::new();
        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::IndirectFifoCtrl,
            &IndirectFifoCtrl::agent_write(IMAGE_CMS, FifoReset::Reset, announced),
        );
        let payload = [0u8; ABOVE_SMBUS_CAP];

        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::IndirectFifoData,
            &payload,
        );
        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::LengthWriteError
        );
        assert!(sink.staged_is_empty());

        write_on(
            &mut iface,
            &mut sink,
            RecoveryCommand::IndirectFifoData,
            &payload,
            Transport::Negotiated(ABOVE_SMBUS_CAP),
        );
        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::NoError
        );
        assert_eq!(sink.staged_len(), ABOVE_SMBUS_CAP);
    }

    #[test]
    fn the_fifo_commands_set_the_general_error_in_every_state_other_than_recovery_mode_ready_and_recovery_pending(
    ) {
        let outside = [
            ReportedState::StatusPending,
            ReportedState::Healthy,
            ReportedState::DeviceError,
            ReportedState::RunningRecoveryImage,
            ReportedState::BootFailure(REASON),
            ReportedState::FatalError,
        ];
        let chunk = [0u8; FIFO_ENTRY_BYTES as usize];
        for reported in outside {
            let (mut iface, mut sink) = (iface(), Staging::new());
            iface.set_device_state(reported);

            write(
                &mut iface,
                &mut sink,
                RecoveryCommand::IndirectFifoCtrl,
                &announce(1),
            );
            assert_eq!(
                protocol_error(&mut iface, &mut sink),
                ProtocolError::General,
                "{reported:?}"
            );

            write(
                &mut iface,
                &mut sink,
                RecoveryCommand::IndirectFifoData,
                &chunk,
            );
            assert_eq!(
                protocol_error(&mut iface, &mut sink),
                ProtocolError::General,
                "{reported:?}"
            );
            assert!(sink.staged_is_empty(), "{reported:?}");

            let mut resp = [0u8; IndirectFifoStatus::SIZE];
            let len = read(
                &mut iface,
                &mut sink,
                RecoveryCommand::IndirectFifoStatus,
                &mut resp,
            );
            assert_eq!(len, 0, "{reported:?}");
            assert_eq!(
                protocol_error(&mut iface, &mut sink),
                ProtocolError::General,
                "{reported:?}"
            );

            // The refused INDIRECT_FIFO_CTRL write announced no image: in
            // recovery mode the sink still refuses an INDIRECT_FIFO_DATA
            // write.
            iface.set_device_state(ReportedState::RecoveryModeReady(REASON));
            write(
                &mut iface,
                &mut sink,
                RecoveryCommand::IndirectFifoData,
                &chunk,
            );
            assert_eq!(
                protocol_error(&mut iface, &mut sink),
                ProtocolError::General,
                "{reported:?}"
            );
        }
    }

    #[test]
    fn the_fifo_commands_are_served_while_the_activation_is_pending() {
        let (mut iface, mut sink) = (iface(), Staging::new());
        iface.set_device_state(ReportedState::RecoveryPending(REASON));

        let mut resp = [0u8; IndirectFifoStatus::SIZE];
        let len = read(
            &mut iface,
            &mut sink,
            RecoveryCommand::IndirectFifoStatus,
            &mut resp,
        );
        assert_eq!(len, IndirectFifoStatus::SIZE);
        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::NoError
        );
    }

    #[test]
    fn a_device_reset_write_with_a_supported_reset_value_is_refused_in_healthy_and_running_recovery_image_with_the_general_error(
    ) {
        for reported in [ReportedState::Healthy, ReportedState::RunningRecoveryImage] {
            let mut iface = iface_with(RESET_CAPABILITIES);
            iface.set_device_state(reported);
            let mut sink = Staging::new();

            write(
                &mut iface,
                &mut sink,
                RecoveryCommand::DeviceReset,
                &DeviceReset::agent_write(
                    ResetControl::ResetDevice,
                    ForcedRecovery::NoForcedRecovery,
                    InterfaceControl::Enabled,
                ),
            );

            assert_eq!(
                protocol_error(&mut iface, &mut sink),
                ProtocolError::General,
                "{reported:?}"
            );
            assert_eq!(iface.take_reset_request(), None, "{reported:?}");
            assert_eq!(
                iface.device_reset().interface_control(),
                InterfaceControl::Disabled,
                "{reported:?}"
            );
        }
    }

    #[test]
    fn a_device_reset_write_with_a_supported_reset_value_is_stored_in_recovery_mode_ready() {
        let mut iface = recovery_mode_iface_with(RESET_CAPABILITIES);
        let mut sink = Staging::new();

        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::DeviceReset,
            &DeviceReset::agent_write(
                ResetControl::ResetManagement,
                ForcedRecovery::NoForcedRecovery,
                InterfaceControl::Enabled,
            ),
        );

        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::NoError
        );
        assert_eq!(
            iface.device_reset().interface_control(),
            InterfaceControl::Enabled
        );
        assert_eq!(
            iface.take_reset_request(),
            Some(ResetControl::ResetManagement)
        );
    }

    #[test]
    fn a_device_reset_write_with_a_reset_value_whose_prot_cap_bit_reads_0_sets_unsupported_parameter_in_every_state(
    ) {
        let states = [
            ReportedState::Healthy,
            ReportedState::RecoveryModeReady(REASON),
        ];
        let unsupported_resets = [
            (ResetControl::ResetDevice, Capabilities::MGMT_RESET),
            (ResetControl::ResetManagement, Capabilities::DEVICE_RESET),
        ];
        for reported in states {
            for (reset, advertised) in unsupported_resets {
                let mut iface = iface_with(Capabilities::IDENTIFICATION | advertised);
                iface.set_device_state(reported);
                let mut sink = Staging::new();

                write(
                    &mut iface,
                    &mut sink,
                    RecoveryCommand::DeviceReset,
                    &DeviceReset::agent_write(
                        reset,
                        ForcedRecovery::NoForcedRecovery,
                        InterfaceControl::Enabled,
                    ),
                );

                assert_eq!(
                    protocol_error(&mut iface, &mut sink),
                    ProtocolError::UnsupportedParameter,
                    "{reported:?} {reset:?}"
                );
                assert_eq!(iface.take_reset_request(), None);
                assert_eq!(
                    iface.device_reset().interface_control(),
                    InterfaceControl::Disabled
                );
            }
        }
    }

    #[test]
    fn a_device_reset_write_of_forced_recovery_sets_unsupported_parameter_while_prot_cap_bit_1_reads_0(
    ) {
        let mut iface =
            recovery_mode_iface_with(Capabilities::IDENTIFICATION | Capabilities::DEVICE_RESET);
        let mut sink = Staging::new();

        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::DeviceReset,
            &DeviceReset::agent_write(
                ResetControl::NoReset,
                ForcedRecovery::RecoveryMode,
                InterfaceControl::Enabled,
            ),
        );

        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::UnsupportedParameter
        );
        assert_eq!(iface.forced_recovery(), ForcedRecovery::NoForcedRecovery);
    }

    #[test]
    fn a_recovery_ctrl_write_selecting_the_image_the_device_holds_sets_unsupported_parameter_and_stores_no_byte(
    ) {
        let (mut iface, mut sink) = (recovery_mode_iface(), Staging::new());

        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::RecoveryCtrl,
            &RecoveryCtrl::agent_write(
                IMAGE_CMS,
                ImageSelection::FromDevice,
                RecoveryImageActivation::Activate,
            ),
        );

        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::UnsupportedParameter
        );
        assert_eq!(iface.take_activation(), None);
        assert_eq!(iface.recovery_ctrl().cms(), ComponentMemorySpace::default());
    }

    #[test]
    fn hw_status_is_served_outside_recovery_mode() {
        let mut iface = iface_with(Capabilities::IDENTIFICATION | Capabilities::HARDWARE_STATUS);
        let mut sink = Staging::new();
        iface.set_device_state(ReportedState::Healthy);

        let mut resp = [0u8; HwStatus::SIZE];
        let len = read(&mut iface, &mut sink, RecoveryCommand::HwStatus, &mut resp);
        assert_eq!(len, HwStatus::SIZE);
        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::NoError
        );
    }

    #[test]
    fn hw_status_is_refused_while_the_state_is_status_pending() {
        let mut iface = iface_with(Capabilities::IDENTIFICATION | Capabilities::HARDWARE_STATUS);
        let mut sink = Staging::new();

        let mut resp = [0u8; HwStatus::SIZE];
        let len = read(&mut iface, &mut sink, RecoveryCommand::HwStatus, &mut resp);
        assert_eq!(len, 0);
        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::UnsupportedCommand
        );
    }

    #[test]
    fn prot_cap_is_served_while_the_state_is_status_pending() {
        let (mut iface, mut sink) = (iface(), Staging::new());

        let mut resp = [0u8; ProtCap::SIZE];
        let len = read(&mut iface, &mut sink, RecoveryCommand::ProtCap, &mut resp);
        assert_eq!(len, ProtCap::SIZE);
    }

    #[test]
    fn an_erot_that_does_not_advertise_hw_status_refuses_the_read() {
        let (mut iface, mut sink) = (iface(), Staging::new());
        iface.set_device_state(ReportedState::Healthy);

        let mut resp = [0u8; HwStatus::SIZE];
        let len = read(&mut iface, &mut sink, RecoveryCommand::HwStatus, &mut resp);
        assert_eq!(len, 0);
        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::UnsupportedCommand
        );
    }

    #[test]
    fn an_erot_without_the_fifo_capability_refuses_the_fifo_commands_in_recovery_mode_ready() {
        let mut iface =
            recovery_mode_iface_with(Capabilities::IDENTIFICATION | Capabilities::PUSH_C_IMAGE);
        let mut sink = Staging::new();

        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::IndirectFifoCtrl,
            &announce(1),
        );
        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::UnsupportedCommand
        );
    }

    #[test]
    fn an_indirect_fifo_data_write_larger_than_the_fifo_space_remaining_sets_the_general_error_stages_no_byte_and_keeps_indirect_fifo_status(
    ) {
        // The FIFO of the default interface holds the SMBus cap, so the FIFO
        // Space Remaining is `SMBUS_MAX_DATA_PAYLOAD` bytes. The negotiated
        // transport cap and the announced size both equal the payload length,
        // so only the comparison of the payload length with the FIFO Space
        // Remaining refuses the write.
        const ONE_BYTE_ABOVE_FIFO_SPACE: usize = SMBUS_MAX_DATA_PAYLOAD + 1;
        let (mut iface, mut sink) = (recovery_mode_iface(), Staging::new());
        let announced =
            FifoEntries::from_bytes_rounded_up(ONE_BYTE_ABOVE_FIFO_SPACE as u64).unwrap();
        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::IndirectFifoCtrl,
            &IndirectFifoCtrl::agent_write(IMAGE_CMS, FifoReset::Reset, announced),
        );
        let status_before = fifo_status_bytes(&iface);
        assert!(ONE_BYTE_ABOVE_FIFO_SPACE as u64 > iface.fifo_status().space_remaining_bytes());

        write_on(
            &mut iface,
            &mut sink,
            RecoveryCommand::IndirectFifoData,
            &[0u8; ONE_BYTE_ABOVE_FIFO_SPACE],
            Transport::Negotiated(ONE_BYTE_ABOVE_FIFO_SPACE),
        );

        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::General
        );
        assert!(sink.staged_is_empty());
        assert_eq!(fifo_status_bytes(&iface), status_before);
    }

    #[test]
    fn an_indirect_fifo_data_write_that_fills_the_fifo_space_remaining_is_staged() {
        let (mut iface, mut sink) = (recovery_mode_iface(), Staging::new());
        let space = iface.fifo_status().space_remaining_bytes() as usize;
        assert_eq!(space, SMBUS_MAX_DATA_PAYLOAD);
        let announced = FifoEntries::from_bytes_rounded_up(space as u64).unwrap();
        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::IndirectFifoCtrl,
            &IndirectFifoCtrl::agent_write(IMAGE_CMS, FifoReset::Reset, announced),
        );

        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::IndirectFifoData,
            &[0u8; SMBUS_MAX_DATA_PAYLOAD],
        );

        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::NoError
        );
        assert_eq!(sink.staged_len(), space);
    }

    #[test]
    fn an_indirect_fifo_data_write_that_is_not_a_multiple_of_the_entry_size_stages_every_byte_and_advances_the_indices_by_the_rounded_up_entries(
    ) {
        const ODD_BYTES: usize = FIFO_ENTRY_BYTES as usize + 1;
        let (mut iface, mut sink) = (recovery_mode_iface(), Staging::new());
        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::IndirectFifoCtrl,
            &announce(2),
        );

        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::IndirectFifoData,
            &[0u8; ODD_BYTES],
        );

        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::NoError
        );
        assert_eq!(sink.staged_len(), ODD_BYTES);
        assert_eq!(iface.fifo_status().write_index(), 2);
        assert_eq!(iface.fifo_status().read_index(), 2);
    }

    #[test]
    fn an_indirect_fifo_data_read_sets_unsupported_command_and_fills_no_byte() {
        let (mut iface, mut sink) = (recovery_mode_iface(), Staging::new());
        let mut resp = [0u8; SMBUS_MAX_DATA_PAYLOAD];

        let len = read(
            &mut iface,
            &mut sink,
            RecoveryCommand::IndirectFifoData,
            &mut resp,
        );

        assert_eq!(len, 0);
        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::UnsupportedCommand
        );
    }

    #[test]
    fn a_device_id_read_returns_the_bytes_the_board_passed() {
        let (mut iface, mut sink) = (iface(), Staging::new());
        let mut resp = [0u8; DEVICE_ID.len()];

        let len = read(&mut iface, &mut sink, RecoveryCommand::DeviceId, &mut resp);

        assert_eq!(len, DEVICE_ID.len());
        assert_eq!(&resp, DEVICE_ID);
    }

    #[test]
    fn a_resp_shorter_than_device_status_fills_no_byte_and_the_next_full_read_serves_the_general_error_in_place_of_the_earlier_error(
    ) {
        let (mut iface, mut sink) = (iface(), Staging::new());
        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::ProtCap,
            &[0u8; ProtCap::SIZE],
        );
        let mut short = [0u8; DeviceStatus::SIZE - 1];

        let len = read(
            &mut iface,
            &mut sink,
            RecoveryCommand::DeviceStatus,
            &mut short,
        );

        assert_eq!(len, 0);
        assert_eq!(short, [0u8; DeviceStatus::SIZE - 1]);
        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::General
        );
        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::NoError
        );
    }

    #[test]
    fn set_crc_error_makes_the_next_device_status_read_serve_the_crc_error_and_clear_it() {
        let (mut iface, mut sink) = (iface(), Staging::new());

        iface.set_crc_error();

        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::CrcError
        );
        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::NoError
        );
    }

    #[test]
    fn set_length_write_error_makes_the_next_device_status_read_serve_the_length_write_error_and_clear_it(
    ) {
        let (mut iface, mut sink) = (iface(), Staging::new());

        iface.set_length_write_error();

        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::LengthWriteError
        );
        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::NoError
        );
    }

    #[test]
    fn a_recovery_ctrl_activate_write_is_stored_while_device_status_reads_healthy() {
        let (mut iface, mut sink) = (iface(), Staging::new());
        iface.set_device_state(ReportedState::Healthy);

        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::RecoveryCtrl,
            &RecoveryCtrl::agent_write(
                IMAGE_CMS,
                ImageSelection::FromCms,
                RecoveryImageActivation::Activate,
            ),
        );

        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::NoError
        );
        assert_eq!(
            iface.take_activation(),
            Some(ActivationRequest {
                cms: IMAGE_CMS,
                selection: ImageSelection::FromCms,
            })
        );
    }

    #[test]
    fn a_device_reset_write_of_forced_recovery_flashless_boot_is_stored_while_prot_cap_advertises_flashless_boot_and_refused_while_the_bit_reads_0(
    ) {
        let write_flashless = |capabilities: Capabilities| {
            let mut iface = recovery_mode_iface_with(capabilities);
            let mut sink = Staging::new();
            write(
                &mut iface,
                &mut sink,
                RecoveryCommand::DeviceReset,
                &DeviceReset::agent_write(
                    ResetControl::NoReset,
                    ForcedRecovery::FlashlessBoot,
                    InterfaceControl::Enabled,
                ),
            );
            let error = protocol_error(&mut iface, &mut sink);
            (error, iface.forced_recovery())
        };

        assert_eq!(
            write_flashless(RESET_CAPABILITIES),
            (ProtocolError::NoError, ForcedRecovery::FlashlessBoot)
        );
        assert_eq!(
            write_flashless(RESET_CAPABILITIES.difference(Capabilities::FLASHLESS_BOOT)),
            (
                ProtocolError::UnsupportedParameter,
                ForcedRecovery::NoForcedRecovery
            )
        );
    }

    #[test]
    fn a_device_reset_write_of_forced_recovery_recovery_mode_is_stored_while_prot_cap_advertises_forced_recovery(
    ) {
        let mut iface = recovery_mode_iface_with(RESET_CAPABILITIES);
        let mut sink = Staging::new();

        write(
            &mut iface,
            &mut sink,
            RecoveryCommand::DeviceReset,
            &DeviceReset::agent_write(
                ResetControl::NoReset,
                ForcedRecovery::RecoveryMode,
                InterfaceControl::Enabled,
            ),
        );

        assert_eq!(
            protocol_error(&mut iface, &mut sink),
            ProtocolError::NoError
        );
        assert_eq!(iface.forced_recovery(), ForcedRecovery::RecoveryMode);
    }
}
