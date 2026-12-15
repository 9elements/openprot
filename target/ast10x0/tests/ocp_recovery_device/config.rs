// Licensed under the Apache-2.0 license
// SPDX-License-Identifier: Apache-2.0

//! The board configuration of the OCP recovery Device image: the I3C target
//! settings, the recovery interface settings and the staging region.
//!
//! Each I3C value matches `slave_target.rs` of the `i3c_irq` target image,
//! which runs on the AST1060 Test Harness.

use core::sync::atomic::{AtomicBool, Ordering};

use ast10x0_peripherals::i3c::IBI_MWR_DATA_MAX;
use ast10x0_peripherals::scu::pinctrl::{self, PinctrlPin};
use openprot_ocp_recovery_api::command::{Length, RecoveryCommand};
use openprot_ocp_recovery_api::regs::{
    Capabilities, FifoEntryCount, FifoSize, HeartbeatPeriod, IndirectFifoStatus, MaxResponseTime,
    MaxTransferSize, RecoveryImageIndex, RecoveryReason, RecoveryReasonCode,
};
use openprot_ocp_recovery_server::RecoveryDeviceConfig;
use openprot_ocp_recovery_transport_i3c::{WriteHeader, MIN_MAX_WRITE_LENGTH, PEC_SIZE};

// ============================================================================
// I3C target
// ============================================================================

/// The I3C bus of the target: PAC `I3c2`, on the HV pads of the Test Harness.
pub const I3C_BUS: u8 = 2;

/// The pin group of [`I3C_BUS`].
pub const I3C_PINCTRL: &[PinctrlPin] = pinctrl::PINCTRL_HVI3C2;

/// The static address the Recovery Agent can assign a dynamic address from
/// with SETDASA.
pub const STATIC_ADDRESS: u8 = 0x09;

/// The Device Characteristics Register the target reports for GETDCR.
pub const DCR: u8 = 0xcc;

/// The Mandatory Data Byte of the target configuration.
pub const MDB: u8 = 0xae;

/// The core clock of the I3C block, in Hz.
pub const CORE_CLK_HZ: u32 = 200_000_000;

/// The SCL rate of I2C transfers on the bus, in Hz.
pub const I2C_SCL_HZ: u32 = 1_000_000;

/// The SCL rate of I3C transfers, in Hz.
pub const I3C_SCL_HZ: u32 = 12_500_000;

/// The high and the low period of the push-pull SCL, in ns. The open-drain
/// periods and the SDA hold time keep the zero of `I3cConfig::new`, so the
/// driver takes the open-drain periods from the I2C Fast-mode Plus timing
/// and the shortest SDA hold it allows.
pub const I3C_PP_SCL_PERIOD_NS: u32 = 36;

/// The flags value of `I3cTargetConfig`, 0 as in the `i3c_irq` target image.
pub const TARGET_FLAGS: u8 = 0;

/// The max write length the transport reports to `serve_private_write`:
/// [`MIN_MAX_WRITE_LENGTH`], the smallest value the transport accepts.
///
/// [`MIN_MAX_WRITE_LENGTH`] is larger than [`IBI_MWR_DATA_MAX`], and the
/// interrupt service captures at most [`IBI_MWR_DATA_MAX`] bytes of 1
/// private write and truncates a longer write to that length, so
/// `serve_private_write` discards a write above [`IBI_MWR_DATA_MAX`] for a
/// wrong frame length. [`MAX_TRANSFER_ENTRY_COUNT`] keeps each
/// `INDIRECT_FIFO_DATA` write inside the capture.
pub const MAX_WRITE_LENGTH: usize = MIN_MAX_WRITE_LENGTH;

// ============================================================================
// Recovery interface
// ============================================================================

/// The capabilities a flashless streaming boot over the FIFO needs.
const CAPABILITIES: Capabilities = Capabilities::IDENTIFICATION
    .union(Capabilities::DEVICE_STATUS)
    .union(Capabilities::PUSH_C_IMAGE_SUPPORT)
    .union(Capabilities::FLASHLESS_BOOT)
    .union(Capabilities::FIFO_CMS_SUPPORT);

/// The code region is the only component memory space of the Device.
const CMS_COUNT: u8 = 1;

/// The length of the fixed fields of `DEVICE_ID`, with no vendor data.
const DEVICE_ID_LEN: usize = match RecoveryCommand::DeviceId.length() {
    Length::Range { min, .. } => min,
    Length::Fixed(_) | Length::Payload { .. } => {
        panic!("the command table gives DEVICE_ID a length range")
    }
};

/// The `DEVICE_ID` response. A product writes the descriptor of the board
/// into the bytes.
const DEVICE_ID: &[u8; DEVICE_ID_LEN] = &[0; DEVICE_ID_LEN];

/// 2^0 microseconds.
const MAX_RESPONSE_TIME: MaxResponseTime = MaxResponseTime { exponent: 0 };

/// The bytes of 1 FIFO entry.
const FIFO_ENTRY_BYTES: usize = FifoEntryCount::new(1).size_in_bytes() as usize;

/// The largest `INDIRECT_FIFO_DATA` write, in FIFO entries: the most entries
/// whose framed write fits the capture of the interrupt service.
const MAX_TRANSFER_ENTRY_COUNT: u32 =
    ((IBI_MWR_DATA_MAX - core::mem::size_of::<WriteHeader>() - PEC_SIZE) / FIFO_ENTRY_BYTES) as u32;

const _: () = assert!(
    MAX_TRANSFER_ENTRY_COUNT > 0,
    "the capture of the interrupt service holds no framed write of 1 FIFO entry"
);

/// The FIFO holds 1 write of the max transfer size and the reserved entries.
const FIFO_ENTRY_COUNT: u32 = MAX_TRANSFER_ENTRY_COUNT + IndirectFifoStatus::RESERVED_ENTRY_COUNT;

/// The `INDIRECT_FIFO_STATUS` of the code region. `code_region` returns
/// `None` for a max transfer size that does not fit the FIFO, and the
/// `panic!` below then stops the build.
const INDIRECT_FIFO_STATUS: IndirectFifoStatus = match IndirectFifoStatus::code_region(
    FifoSize {
        entry_count: FifoEntryCount::new(FIFO_ENTRY_COUNT),
    },
    MaxTransferSize {
        entry_count: FifoEntryCount::new(MAX_TRANSFER_ENTRY_COUNT),
    },
) {
    Some(status) => status,
    None => panic!("the max transfer size fits the FIFO"),
};

/// The settings of the recovery interface.
pub const RECOVERY_CONFIG: RecoveryDeviceConfig<DEVICE_ID_LEN> = RecoveryDeviceConfig {
    capabilities: CAPABILITIES,
    cms_count: CMS_COUNT,
    max_response_time: MAX_RESPONSE_TIME,
    heartbeat_period: HeartbeatPeriod::NOT_SUPPORTED,
    device_id: DEVICE_ID,
    indirect_fifo_status: INDIRECT_FIFO_STATUS,
};

/// The recovery reason the Device reports at boot: the Recovery Agent streams
/// the image.
pub const RECOVERY_REASON: RecoveryReasonCode =
    RecoveryReasonCode::spec(RecoveryReason::FlashlessStreamingBoot);

/// The image the Device waits for.
pub const FIRST_IMAGE: RecoveryImageIndex = match RecoveryImageIndex::new(0) {
    Some(index) => index,
    None => panic!("the image index 0 fits the field"),
};

// ============================================================================
// Staging region
// ============================================================================

/// The capacity of the staging region, in bytes.
pub const STAGING_CAPACITY: usize = 64 * 1024;

/// The RAM that receives the image the Recovery Agent pushes. Only
/// [`take_staging_region`] reads or writes the array.
static mut STAGING_REGION: [u8; STAGING_CAPACITY] = [0; STAGING_CAPACITY];

/// The first [`take_staging_region`] sets the flag.
static STAGING_REGION_TAKEN: AtomicBool = AtomicBool::new(false);

/// Returns the staging region on the first call and `None` on every later
/// call, so 1 caller holds the region.
pub fn take_staging_region() -> Option<&'static mut [u8]> {
    if STAGING_REGION_TAKEN.swap(true, Ordering::AcqRel) {
        return None;
    }
    let region = &raw mut STAGING_REGION;
    // SAFETY: the swap above returns `false` to 1 caller only, so the
    // reference below is the only reference to `STAGING_REGION`.
    Some(unsafe { &mut *region })
}
