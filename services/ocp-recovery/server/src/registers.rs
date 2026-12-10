// Licensed under the Apache-2.0 license
// SPDX-License-Identifier: Apache-2.0

//! The register values the eRoT serves to the Recovery Agent.
//!
//! [`RecoveryInterface`] holds each register of the recovery interface the
//! eRoT serves. The module defines no byte layout, because the layouts live
//! in `openprot_ocp_recovery_api::regs`.

use openprot_ocp_recovery_api::command::{RecoveryCommand, Transport};
use openprot_ocp_recovery_api::regs::{
    ComponentMemorySpace, DeviceReset, DeviceState, DeviceStatus, ForcedRecovery, HwStatus,
    ImageIndex, ImageSelection, IndirectFifoCtrl, IndirectFifoStatus, ProtCap, ProtocolError,
    RecoveryCtrl, RecoveryImageActivation, RecoveryState, RecoveryStatus, ReportedState,
    ResetControl,
};

// ============================================================================
// ActivationRequest
// ============================================================================

/// An activation the Recovery Agent requested through `RECOVERY_CTRL`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivationRequest {
    /// The component memory space the Recovery Agent selected.
    pub cms: ComponentMemorySpace,
    /// Where the Recovery Agent pointed the eRoT for the image.
    pub selection: ImageSelection,
}

// ============================================================================
// RecoveryInterface
// ============================================================================

/// Every register of the recovery interface the eRoT serves.
///
/// The recovery flow moves the device state and the recovery status with
/// [`Self::set_device_state`] and [`Self::set_recovery_status`], and reads
/// the commands of the Recovery Agent with [`Self::take_activation`] and
/// [`Self::take_reset_request`]. Both methods clear the field they
/// return. The spec marks the activation field of `RECOVERY_CTRL` and the
/// reset control field of `DEVICE_RESET` "Write 1, Device Clears", so the
/// Recovery Agent reads the command value only until the eRoT has acted.
pub struct RecoveryInterface {
    /// Preformatted `DEVICE_ID` response, laid out by the board.
    device_id: &'static [u8],
    prot_cap: ProtCap,
    device_status: DeviceStatus,
    device_reset: DeviceReset,
    recovery_ctrl: RecoveryCtrl,
    recovery_status: RecoveryStatus,
    hw_status: HwStatus,
    fifo_ctrl: IndirectFifoCtrl,
    fifo_status: IndirectFifoStatus,
}

/// Construction and the setters of the recovery flow.
impl RecoveryInterface {
    /// Builds the interface the eRoT starts with.
    ///
    /// `prot_cap` carries the capabilities the board advertises, `device_id`
    /// the preformatted identity block, and `fifo_status` describes the code
    /// region the staging memory backs. The state in `DEVICE_STATUS` starts
    /// at [`ReportedState::StatusPending`] and the state in `RECOVERY_STATUS`
    /// at [`RecoveryState::NotInRecovery`]. The recovery flow moves both.
    ///
    /// `device_id` has `N` bytes, and `N` has to lie in the length range the
    /// command table of the api crate gives `DEVICE_ID`. The build fails for
    /// an `N` outside the range.
    pub fn new<const N: usize>(
        prot_cap: ProtCap,
        device_id: &'static [u8; N],
        fifo_status: IndirectFifoStatus,
    ) -> Self {
        const {
            // The length check of `DEVICE_ID` does not read the transport,
            // because the command has a ranged length. The `Transport::Smbus`
            // argument does not change the result.
            assert!(
                RecoveryCommand::DeviceId
                    .length()
                    .accepts(N, Transport::Smbus),
                "DEVICE_ID has a length outside the range of the command table"
            );
        }
        Self {
            device_id,
            prot_cap,
            device_status: DeviceStatus::pending(),
            device_reset: DeviceReset::default(),
            recovery_ctrl: RecoveryCtrl::default(),
            recovery_status: RecoveryStatus::default(),
            hw_status: HwStatus::default(),
            fifo_ctrl: IndirectFifoCtrl::default(),
            fifo_status,
        }
    }

    /// Reports a state for `DEVICE_STATUS` and the reason code that belongs
    /// with it.
    pub fn set_device_state(&mut self, reported: ReportedState) {
        self.device_status.set_state(reported);
    }

    /// Reports how far the eRoT has come with 1 image in `RECOVERY_STATUS`.
    pub fn set_recovery_status(&mut self, state: RecoveryState, image: ImageIndex) {
        self.recovery_status.set(state, image);
    }

    /// Advances the `DEVICE_STATUS` heartbeat counter.
    pub fn tick_heartbeat(&mut self) {
        self.device_status.tick_heartbeat();
    }

    /// The `HW_STATUS` register, which the board fills.
    pub fn hw_status_mut(&mut self) -> &mut HwStatus {
        &mut self.hw_status
    }
}

/// Writers for the register values. Through these writers `dispatch` stores
/// the writes of the Recovery Agent and sets the protocol error of a
/// refused access. The writers stay inside the crate, so the recovery flow and
/// the transport server change a register only through the public setters.
impl RecoveryInterface {
    pub(crate) fn device_status_mut(&mut self) -> &mut DeviceStatus {
        &mut self.device_status
    }

    pub(crate) fn device_reset_mut(&mut self) -> &mut DeviceReset {
        &mut self.device_reset
    }

    pub(crate) fn recovery_ctrl_mut(&mut self) -> &mut RecoveryCtrl {
        &mut self.recovery_ctrl
    }

    pub(crate) fn fifo_ctrl_mut(&mut self) -> &mut IndirectFifoCtrl {
        &mut self.fifo_ctrl
    }

    pub(crate) fn fifo_status_mut(&mut self) -> &mut IndirectFifoStatus {
        &mut self.fifo_status
    }
}

/// The commands of the Recovery Agent, which the recovery flow takes.
impl RecoveryInterface {
    /// Takes a pending activation request and clears the activation byte.
    /// The Recovery Agent reads [`RecoveryImageActivation::DoNotActivate`] from
    /// `RECOVERY_CTRL` afterwards. The component memory space and the image
    /// selection keep their values.
    ///
    /// Returns `None` while the activation byte holds
    /// [`RecoveryImageActivation::DoNotActivate`].
    pub fn take_activation(&mut self) -> Option<ActivationRequest> {
        match self.recovery_ctrl.activation() {
            RecoveryImageActivation::DoNotActivate => None,
            RecoveryImageActivation::Activate => {
                self.recovery_ctrl.clear_activation();
                Some(ActivationRequest {
                    cms: self.recovery_ctrl.cms(),
                    selection: self.recovery_ctrl.image_selection(),
                })
            }
        }
    }

    /// Takes a pending reset command and clears the reset control byte of
    /// `DEVICE_RESET`. The forced-recovery and interface bytes keep their
    /// values, because the spec says the Device clears only the reset
    /// control byte.
    ///
    /// Returns `None` while the reset control byte holds
    /// [`ResetControl::NoReset`].
    pub fn take_reset_request(&mut self) -> Option<ResetControl> {
        match self.device_reset.reset_control() {
            ResetControl::NoReset => None,
            reset @ (ResetControl::ResetDevice | ResetControl::ResetManagement) => {
                self.device_reset.clear_reset_control();
                Some(reset)
            }
        }
    }

    /// The forced-recovery mode the Recovery Agent selected for the next
    /// platform reset. The byte keeps its value after the read, because the
    /// spec says the Device clears only the reset control byte.
    pub fn forced_recovery(&self) -> ForcedRecovery {
        self.device_reset.forced_recovery()
    }
}

/// Methods that the transport server calls.
impl RecoveryInterface {
    /// Sets [`ProtocolError::CrcError`] for the Recovery Agent to read.
    /// The transport server calls `set_crc_error` for a write whose
    /// integrity check failed, because the transport server sees the check
    /// and `dispatch` sees only the payload. The call replaces an error that
    /// `dispatch` set earlier and the Recovery Agent has not read yet. The
    /// next `DEVICE_STATUS` read serves the CRC error and clears the protocol
    /// error byte. If `dispatch` refuses an access before that read, the
    /// protocol error of the refusal replaces the CRC error.
    pub fn set_crc_error(&mut self) {
        self.device_status
            .set_protocol_error(ProtocolError::CrcError);
    }

    /// Sets [`ProtocolError::LengthWriteError`] for the Recovery Agent to
    /// read. The transport server calls `set_length_write_error` when the
    /// frame length or the length field does not match the payload, because
    /// `dispatch` sees only the payload. The length write error replaces any
    /// protocol error that the Recovery Agent has not read yet. `dispatch` or
    /// [`Self::set_crc_error`] can have set that protocol error. The next
    /// `DEVICE_STATUS` read serves and clears the protocol error byte, as
    /// [`Self::set_crc_error`] describes.
    pub fn set_length_write_error(&mut self) {
        self.device_status
            .set_protocol_error(ProtocolError::LengthWriteError);
    }
}

/// Readers of the register values.
impl RecoveryInterface {
    /// The capabilities `new` stored from the board values. No setter changes
    /// the capabilities.
    pub fn prot_cap(&self) -> &ProtCap {
        &self.prot_cap
    }

    /// The identity block `new` stored from the board. No setter changes the
    /// identity block.
    pub fn device_id(&self) -> &'static [u8] {
        self.device_id
    }

    /// Byte 0 of `DEVICE_STATUS`. `new` sets `StatusPending` and
    /// `set_device_state` changes the byte.
    pub fn device_state(&self) -> DeviceState {
        self.device_status.reported().state()
    }

    /// `new` sets the recovery status `NotInRecovery`, and
    /// `set_recovery_status` changes the recovery status.
    pub fn recovery_status(&self) -> &RecoveryStatus {
        &self.recovery_status
    }

    /// The board writes the value through `hw_status_mut`.
    pub fn hw_status(&self) -> &HwStatus {
        &self.hw_status
    }

    /// `dispatch` stores a write of the Recovery Agent as the value, and
    /// `take_activation` clears the activation byte.
    pub fn recovery_ctrl(&self) -> &RecoveryCtrl {
        &self.recovery_ctrl
    }

    /// `dispatch` stores a write of the Recovery Agent as the value, and
    /// `take_reset_request` clears the reset control byte.
    pub fn device_reset(&self) -> &DeviceReset {
        &self.device_reset
    }

    /// `dispatch` stores a write of the Recovery Agent as the value. No method
    /// of the recovery flow changes the value.
    pub fn fifo_ctrl(&self) -> &IndirectFifoCtrl {
        &self.fifo_ctrl
    }

    /// The code region `new` stored from the board values. `dispatch` changes
    /// only the indices, with each reset and each data write of the Recovery
    /// Agent.
    pub fn fifo_status(&self) -> &IndirectFifoStatus {
        &self.fifo_status
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openprot_ocp_recovery_api::regs::{
        Capabilities, FifoEntries, FifoSize, Heartbeat, HeartbeatPeriod, InterfaceControl,
        MaxResponseTime, MaxTransfer, ReasonCode, RecoveryReason,
    };

    /// The shortest `DEVICE_ID` the command table accepts.
    const DEVICE_ID: &[u8; 24] = &[0; 24];

    /// The number of component memory spaces `PROT_CAP` reports.
    const CMS_COUNT: u8 = 1;

    /// An arbitrary component memory space, to tell it from the default.
    const IMAGE_CMS: ComponentMemorySpace = ComponentMemorySpace::new(0x5a);

    /// A pair of sizes `IndirectFifoStatus::code_region` accepts.
    const FIFO_SIZE: FifoSize = FifoSize {
        entries: FifoEntries::new(64),
    };
    const MAX_TRANSFER: MaxTransfer = MaxTransfer {
        entries: FifoEntries::new(8),
    };

    fn iface() -> RecoveryInterface {
        let prot_cap = ProtCap::new(
            Capabilities::IDENTIFICATION,
            CMS_COUNT,
            MaxResponseTime { exponent: 0 },
            HeartbeatPeriod::NOT_SUPPORTED,
        );
        let fifo_status = IndirectFifoStatus::code_region(FIFO_SIZE, MAX_TRANSFER)
            .expect("the sizes are a valid code region");
        RecoveryInterface::new(prot_cap, DEVICE_ID, fifo_status)
    }

    /// Stores a write of the Recovery Agent in `RECOVERY_CTRL`.
    fn write_recovery_ctrl(
        iface: &mut RecoveryInterface,
        selection: ImageSelection,
        activation: RecoveryImageActivation,
    ) {
        let bytes = RecoveryCtrl::agent_write(IMAGE_CMS, selection, activation);
        iface.recovery_ctrl.apply_agent_write(&bytes).unwrap();
    }

    /// Stores a write of the Recovery Agent in `DEVICE_RESET`.
    fn write_device_reset(
        iface: &mut RecoveryInterface,
        reset: ResetControl,
        forced: ForcedRecovery,
    ) {
        let bytes = DeviceReset::agent_write(reset, forced, InterfaceControl::Enabled);
        iface.device_reset.apply_agent_write(&bytes).unwrap();
    }

    #[test]
    fn a_new_interface_reports_status_pending_and_not_in_recovery() {
        let iface = iface();
        assert_eq!(iface.device_state(), DeviceState::StatusPending);
        assert_eq!(
            iface.recovery_status().state(),
            Ok(RecoveryState::NotInRecovery)
        );
    }

    #[test]
    fn set_device_state_changes_the_state_that_device_state_reads() {
        let mut iface = iface();
        let code = ReasonCode::spec(RecoveryReason::FlashlessStreamingBoot);
        iface.set_device_state(ReportedState::RecoveryModeReady(code));
        assert_eq!(iface.device_state(), DeviceState::RecoveryModeReady);
    }

    #[test]
    fn set_recovery_status_reports_the_state_and_the_image() {
        let mut iface = iface();
        let image = ImageIndex::new(ImageIndex::MAX).unwrap();
        iface.set_recovery_status(RecoveryState::AwaitingImage, image);
        assert_eq!(
            iface.recovery_status().state(),
            Ok(RecoveryState::AwaitingImage)
        );
        assert_eq!(iface.recovery_status().image(), image);
    }

    #[test]
    fn tick_heartbeat_advances_the_counter() {
        let mut iface = iface();
        assert_eq!(iface.device_status.heartbeat(), Heartbeat::ZERO);
        iface.tick_heartbeat();
        assert_eq!(iface.device_status.heartbeat(), Heartbeat::ZERO.next());
    }

    #[test]
    fn take_activation_returns_the_request_once_and_clears_the_activation_byte() {
        let mut iface = iface();
        write_recovery_ctrl(
            &mut iface,
            ImageSelection::FromCms,
            RecoveryImageActivation::Activate,
        );

        assert_eq!(
            iface.take_activation(),
            Some(ActivationRequest {
                cms: IMAGE_CMS,
                selection: ImageSelection::FromCms,
            })
        );
        assert_eq!(iface.take_activation(), None);
        let ctrl = iface.recovery_ctrl();
        assert_eq!(ctrl.activation(), RecoveryImageActivation::DoNotActivate);
        assert_eq!(ctrl.cms(), IMAGE_CMS);
        assert_eq!(ctrl.image_selection(), ImageSelection::FromCms);
    }

    #[test]
    fn take_activation_returns_none_while_the_activation_byte_holds_do_not_activate() {
        let mut iface = iface();
        write_recovery_ctrl(
            &mut iface,
            ImageSelection::FromCms,
            RecoveryImageActivation::DoNotActivate,
        );
        assert_eq!(iface.take_activation(), None);
    }

    #[test]
    fn take_reset_request_returns_each_reset_and_clears_only_the_reset_control() {
        for reset in [ResetControl::ResetDevice, ResetControl::ResetManagement] {
            let mut iface = iface();
            write_device_reset(&mut iface, reset, ForcedRecovery::RecoveryMode);

            assert_eq!(iface.take_reset_request(), Some(reset));
            assert_eq!(iface.take_reset_request(), None);
            assert_eq!(iface.device_reset().reset_control(), ResetControl::NoReset);
            assert_eq!(iface.forced_recovery(), ForcedRecovery::RecoveryMode);
            assert_eq!(
                iface.device_reset().interface_control(),
                InterfaceControl::Enabled
            );
        }
    }

    #[test]
    fn take_reset_request_returns_none_while_the_reset_control_holds_no_reset() {
        let mut iface = iface();
        write_device_reset(
            &mut iface,
            ResetControl::NoReset,
            ForcedRecovery::FlashlessBoot,
        );
        assert_eq!(iface.take_reset_request(), None);
    }

    #[test]
    fn forced_recovery_keeps_its_value_across_reads() {
        let mut iface = iface();
        write_device_reset(
            &mut iface,
            ResetControl::NoReset,
            ForcedRecovery::FlashlessBoot,
        );
        assert_eq!(iface.forced_recovery(), ForcedRecovery::FlashlessBoot);
        assert_eq!(iface.forced_recovery(), ForcedRecovery::FlashlessBoot);
    }
}
