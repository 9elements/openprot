// Licensed under the Apache-2.0 license
// SPDX-License-Identifier: Apache-2.0

//! OCP recovery Device over I3C on the AST1060, for a Recovery Agent test.
//!
//! The Device image holds the recovery interface and no orchestrator. The
//! kernel main thread brings up the I3C target, reports recovery mode through
//! the recovery flow, and then serves each private write of the Recovery
//! Agent with `serve_private_write`. The thread stages the recovery image in
//! the staging region of the board configuration and logs an activation. The
//! Device image holds no verify or boot path.

#![no_std]
#![no_main]

mod bus;
mod config;
mod staging;

use core::cell::RefCell;

use ast10x0_board::{Ast10x0Board, Ast10x0BoardDescriptor};
use ast10x0_peripherals::i3c::{
    i3c_ibi_workq_consumer, Ast1060I3c, I3cConfig, I3cController, I3cTargetConfig, IbiWork,
    LAST_TARGET_RD_RESP,
};
use codegen as _;
use console_backend as _;
use cortex_m::peripheral::NVIC;
use entry as _;
use kernel::Kernel;
use openprot_hal_blocking::i3c_hardware::DynamicAddress;
use openprot_ocp_recovery_api::regs::{DeviceRecoveryStatus, ReportedState};
use openprot_ocp_recovery_server::{FlowLoopback, RecoveryDeviceServer, RecoveryFlow};
use openprot_ocp_recovery_transport_i3c::{
    serve_private_write, FrameOutcome, I3cTargetBus, StagedReadSelect,
};
use target_common::{declare_target, TargetInterface};
use util_pec::SoftwarePec;

use crate::bus::TargetBus;
use crate::staging::SliceStaging;

pub struct Target {}

/// The driver type of the I3C target. A named `fn` keeps the type nameable.
type I3cHw = Ast1060I3c<fn(u32)>;

/// The time 1 spin-loop hint takes, in ns: the rough figure the `i3c_irq`
/// target image uses.
const NS_PER_SPIN: u32 = 100;

/// The quiet time on the bus before the serving loop logs changed
/// [`BenchCounts`]. The UART write of the log line holds a spin lock that
/// masks interrupts until the UART sent the line, so the I3C interrupt and a
/// private write that arrives during the print wait for the print.
const LOG_QUIET_NS: u32 = 50_000_000;

/// [`LOG_QUIET_NS`] in idle loop passes. A pass takes longer than 1 spin-loop
/// hint, so the real quiet time is longer than [`LOG_QUIET_NS`].
const LOG_QUIET_PASSES: u32 = LOG_QUIET_NS / NS_PER_SPIN;

/// The delay hook of the driver. The delay is rough, because
/// [`NS_PER_SPIN`] is an estimate.
fn yield_delay(ns: u32) {
    for _ in 0..(ns / NS_PER_SPIN) {
        core::hint::spin_loop();
    }
}

/// Builds the target configuration from the board configuration.
fn build_config() -> Result<I3cConfig, &'static str> {
    let mut config = I3cConfig::new()
        .core_clk_hz(config::CORE_CLK_HZ)
        .secondary(true)
        .i2c_scl_hz(config::I2C_SCL_HZ)
        .i3c_scl_hz(config::I3C_SCL_HZ)
        .i3c_pp_scl_hi_period_ns(config::I3C_PP_SCL_PERIOD_NS)
        .i3c_pp_scl_lo_period_ns(config::I3C_PP_SCL_PERIOD_NS)
        .dcr(config::DCR)
        .target_config(I3cTargetConfig::new(
            config::TARGET_FLAGS,
            Some(config::STATIC_ADDRESS),
            config::MDB,
        ));
    config.init_runtime_fields();
    config
        .validate_clock()
        .map_err(|_| "invalid clock configuration")?;
    Ok(config)
}

fn run() -> Result<(), &'static str> {
    let board = Ast10x0Board::new(Ast10x0BoardDescriptor {
        pinctrl_groups: &[config::I3C_PINCTRL],
        i2c_buses: &[],
    });
    // SAFETY: the only call, at boot, with exclusive access to the board.
    unsafe { board.init() }.map_err(|_| "board init failed")?;

    let region = config::take_staging_region().ok_or("staging region already taken")?;
    let device = RefCell::new(RecoveryDeviceServer::new(
        config::RECOVERY_CONFIG,
        SliceStaging::new(region),
    ));
    let mut flow = RecoveryFlow::new(FlowLoopback::new(&device));
    flow.set_device_state(ReportedState::RecoveryMode(config::RECOVERY_REASON))
        .map_err(|_| "set_device_state failed")?;
    flow.set_recovery_status(
        DeviceRecoveryStatus::AwaitingRecoveryImage,
        config::FIRST_IMAGE,
    )
    .map_err(|_| "set_recovery_status failed")?;

    let mut i3c_config = build_config()?;
    // SAFETY: the image owns I3C bus `I3C_BUS` and the matching PAC blocks.
    let hw = unsafe { I3cHw::new(config::I3C_BUS, yield_delay) }.ok_or("invalid I3C bus")?;
    let mut ctrl = I3cController::new(hw, &mut i3c_config)
        .start()
        .map_err(|_| "I3C target start failed")?;
    let mut work =
        i3c_ibi_workq_consumer(usize::from(config::I3C_BUS)).ok_or("I3C work queue unavailable")?;
    // SAFETY: `start` registered the interrupt handler and initialized the
    // hardware, so the interrupt finds the driver ready.
    unsafe { NVIC::unmask(ast1060_pac::Interrupt::i3c2) };
    pw_log::info!(
        "OCP recovery Device: static address 0x{:02x}, waiting for a dynamic address",
        config::STATIC_ADDRESS as u32
    );

    let mut bus = TargetBus::new(&mut ctrl);
    let mut staged = StagedReadSelect::default();
    let mut counts = BenchCounts::default();
    let mut logged = BenchCounts::default();
    let mut idle_passes: u32 = 0;
    let mut last_state = [0u32; 4];
    loop {
        let Some(item) = work.dequeue() else {
            idle_passes = idle_passes.saturating_add(1);
            counts.cancels = bus.cancels();
            if idle_passes >= LOG_QUIET_PASSES {
                // PROBE: the engine registers, once for each change, after the
                // same quiet time as the counts.
                // SAFETY: read-only access to the registers of I3C bus 2.
                let regs = unsafe { &*ast1060_pac::I3c2::ptr() };
                let state = [
                    regs.i3cd000().read().bits(),
                    regs.i3cd054().read().bits(),
                    regs.i3cd03c().read().bits(),
                    LAST_TARGET_RD_RESP.load(core::sync::atomic::Ordering::Relaxed),
                ];
                if state != last_state {
                    pw_log::info!(
                        "ENGINE ctrl={:08x} present={:08x} status={:08x} last_read_response={:08x}",
                        state[0] as u32,
                        state[1] as u32,
                        state[2] as u32,
                        state[3] as u32
                    );
                    last_state = state;
                }
            }
            if idle_passes >= LOG_QUIET_PASSES && counts != logged {
                pw_log::info!(
                    "Kept={} Cancels={}",
                    counts.kept as u32,
                    counts.cancels as u32
                );
                logged = counts;
            }
            core::hint::spin_loop();
            // A halted engine NACKs every transfer, so no write could wake the
            // loop to resume it.
            let _ = bus.controller().target_resume_if_halted();
            continue;
        };
        idle_passes = 0;
        match item {
            IbiWork::TargetMasterWrite { len, data, .. } => {
                let outcome = serve_frame(
                    &device,
                    &mut bus,
                    &mut staged,
                    data.get(..usize::from(len)).unwrap_or(&[]),
                );
                if outcome == Some(FrameOutcome::ReadKept) {
                    counts.kept = counts.kept.wrapping_add(1);
                }
                report_activation(&device, &mut flow);
            }
            IbiWork::TargetDaAssignment => {
                bus.controller().target_on_dynamic_address_assigned();
                if let Some(address) = bus.controller().target_dynamic_address() {
                    pw_log::info!("Dynamic address 0x{:02x}", address as u32);
                }
            }
            IbiWork::Overflow => {
                // The staged response answers the last write the loop served.
                // The lost writes would have replaced the response, so the
                // next read would return the wrong register.
                pw_log::error!("I3C work queue overflow: the target lost writes");
                if bus.discard_staged_private_read().is_err() {
                    pw_log::error!("I3C target driver refused the discard");
                }
            }
            IbiWork::HotJoin | IbiWork::Sirq { .. } => {}
        }
    }
}

/// The counts the serving loop logs for a bench run. Both counts wrap at
/// `u32::MAX`.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
struct BenchCounts {
    /// Read selects for which `serve_private_write` kept the staged frame,
    /// from [`FrameOutcome::ReadKept`].
    kept: u32,
    /// Calls to `target_cancel_response` that returned `Ok`, from
    /// [`TargetBus::cancels`].
    cancels: u32,
}

/// Serves 1 private write of the Recovery Agent. `serve_frame` drops a frame
/// that arrives before the target holds a dynamic address and returns `None`
/// for a dropped frame and for a failed bus call.
fn serve_frame(
    device: &RefCell<RecoveryDeviceServer<SliceStaging>>,
    bus: &mut TargetBus<'_, '_>,
    staged: &mut StagedReadSelect,
    frame: &[u8],
) -> Option<FrameOutcome> {
    let Some(address) = bus
        .controller()
        .target_dynamic_address()
        .and_then(|address| DynamicAddress::try_from(address).ok())
    else {
        pw_log::error!("Private write before a dynamic address: the target drops it");
        return None;
    };
    let Ok(mut device) = device.try_borrow_mut() else {
        pw_log::error!("Recovery flow holds the server: the target drops the write");
        return None;
    };
    let Ok(outcome) = serve_private_write(&mut device, bus, staged, &SoftwarePec, address, frame)
    else {
        pw_log::error!("I3C target driver refused the staging or the discard");
        return None;
    };
    Some(outcome)
}

/// Logs an activation the Recovery Agent wrote to `RECOVERY_CTRL`, with the
/// number of bytes staged.
fn report_activation(
    device: &RefCell<RecoveryDeviceServer<SliceStaging>>,
    flow: &mut RecoveryFlow<FlowLoopback<'_, SliceStaging>>,
) {
    match flow.take_activation() {
        Ok(Some(_)) => {
            let Ok(device) = device.try_borrow() else {
                pw_log::error!("Activation: the recovery flow holds the server");
                return;
            };
            let staged = device.sink().staged().len();
            pw_log::info!("Activation: {} bytes staged", staged as u32);
        }
        Ok(None) => {}
        Err(_) => pw_log::error!("Recovery flow refused take_activation"),
    }
}

pub fn i3c2_irq<K: Kernel>(_k: K) {
    ast10x0_peripherals::i3c::dispatch_i3c_irq(usize::from(config::I3C_BUS));
}

codegen::declare_kernel_interrupt_handlers!();

impl TargetInterface for Target {
    const NAME: &'static str = "AST10x0 OCP recovery Device over I3C";

    fn main() -> ! {
        if let Err(error) = run() {
            pw_log::error!("OCP recovery Device stopped: {}", error as &str);
        }
        #[expect(clippy::empty_loop)]
        loop {}
    }
}

declare_target!(Target);
