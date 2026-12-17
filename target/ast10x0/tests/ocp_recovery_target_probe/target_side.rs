// Licensed under the Apache-2.0 license
// SPDX-License-Identifier: Apache-2.0

//! I3C target probe, target side (device B): stages the frames the controller
//! asks for, to find the TX FIFO depth and to see how the target behaves after
//! `target_cancel_response`.
//!
//! The controller writes 3 bytes, an op code and a little-endian length `n`:
//! 1 stages `n` bytes (the bytes 0, 1, 2, ...), 2 cancels the staged frame, 3
//! cancels and then stages `n` bytes, which is what `serve_private_write`
//! does when a write arrives while a frame is staged. Experiment only.

#![no_std]
#![no_main]

use ast10x0_board::{Ast10x0Board, Ast10x0BoardDescriptor};
use ast10x0_peripherals::i3c::{
    i3c_ibi_workq_consumer, take_target_read_done, Ast1060I3c, I3cConfig, I3cController,
    I3cTargetConfig, IbiWork,
};
use ast10x0_peripherals::scu::pinctrl;
use codegen as _;
use console_backend as _;
use cortex_m::peripheral::NVIC;
use entry as _;
use kernel::Kernel;
use target_common::{declare_target, TargetInterface};

pub struct Target {}

type I3cHw = Ast1060I3c<fn(u32)>;

const MAX_FRAME: usize = 600;

/// Idle spins (about 1.3 million a second) after which a staged frame that was
/// not read is cancelled: about 100 ms.
const EXPIRE_SPINS: u32 = 130_000;
static mut FRAME: [u8; MAX_FRAME] = [0; MAX_FRAME];

fn yield_delay(ns: u32) {
    for _ in 0..(ns / 100) {
        core::hint::spin_loop();
    }
}

#[inline(never)]
fn build_config() -> Result<I3cConfig, &'static str> {
    let mut config = I3cConfig::new()
        .core_clk_hz(200_000_000)
        .secondary(true)
        .i2c_scl_hz(1_000_000)
        .i3c_scl_hz(12_500_000)
        .i3c_pp_scl_hi_period_ns(36)
        .i3c_pp_scl_lo_period_ns(36)
        .dcr(0xcc)
        .target_config(I3cTargetConfig::new(0, Some(9), 0xae));
    config.init_runtime_fields();
    config
        .validate_clock()
        .map_err(|_| "invalid clock configuration")?;
    Ok(config)
}

/// The registers that say what the target is doing, logged once around a cancel.
fn dump(when: &str, handled: u32) {
    // SAFETY: read-only access to the registers of I3C bus 2.
    let regs = unsafe { &*ast1060_pac::I3c2::ptr() };
    pw_log::info!(
        "REGS {} #{} ctrl={:08x} addr={:08x} evt={:08x} present={:08x} status={:08x} en={:08x} queue={:08x}",
        when as &str,
        handled as u32,
        regs.i3cd000().read().bits() as u32,
        regs.i3cd004().read().bits() as u32,
        regs.i3cd038().read().bits() as u32,
        regs.i3cd054().read().bits() as u32,
        regs.i3cd03c().read().bits() as u32,
        regs.i3cd040().read().bits() as u32,
        regs.i3cd04c().read().bits() as u32
    );
}

/// Variant 4: reset the queues with the target left on the bus.
fn reset_queues_only() {
    // SAFETY: the registers of I3C bus 2, written from the main thread only.
    let regs = unsafe { &*ast1060_pac::I3c2::ptr() };
    regs.i3cd034().write(|w| {
        w.tx_buffer_sw_rst()
            .set_bit()
            .cmd_queue_sw_rst()
            .set_bit()
            .response_queue_sw_rst()
            .set_bit()
            .rx_buffer_sw_rst()
            .set_bit()
    });
    while regs.i3cd034().read().bits() != 0 {}
}

/// Variant 5: set the slave event control to what it was before the cancel.
fn restore_events() {
    // SAFETY: as above.
    let regs = unsafe { &*ast1060_pac::I3c2::ptr() };
    regs.i3cd038().write(|w| unsafe { w.bits(0x0b) });
}

#[inline(never)]
fn run() -> Result<(), &'static str> {
    let board = Ast10x0Board::new(Ast10x0BoardDescriptor {
        pinctrl_groups: &[pinctrl::PINCTRL_HVI3C2],
        i2c_buses: &[],
    });
    // SAFETY: the only call, at boot, with exclusive access to the board.
    unsafe { board.init() }.map_err(|_| "board init failed")?;
    let mut config = build_config()?;
    // SAFETY: the image owns I3C bus 2.
    let hw = unsafe { I3cHw::new(2, yield_delay) }.ok_or("invalid I3C bus")?;
    let mut ctrl = I3cController::new(hw, &mut config)
        .start()
        .map_err(|_| "target start failed")?;
    let mut work = i3c_ibi_workq_consumer(2).ok_or("work queue unavailable")?;
    // SAFETY: `start` registered the handler and initialized the hardware.
    unsafe { NVIC::unmask(ast1060_pac::Interrupt::i3c2) };
    pw_log::info!("target probe: waiting for a dynamic address");

    let mut idle = 0u32;
    let mut handled = 0u32;
    // Idle spins since a frame was staged and not read; `None` for no frame.
    let mut staged_for: Option<u32> = None;
    let mut resumed = 0u32;
    loop {
        let Some(item) = work.dequeue() else {
            core::hint::spin_loop();
            // A status line after 2 s of idle, so logging does not slow a write.
            idle = idle.wrapping_add(1);
            if let Some(spins) = staged_for {
                if take_target_read_done(2) {
                    staged_for = None;
                } else if spins >= EXPIRE_SPINS {
                    // The deadline of a staged response: cancel it.
                    let _ = ctrl.target_cancel_response();
                    staged_for = None;
                } else {
                    staged_for = Some(spins + 1);
                }
            }
            // The engine halts after a transfer it could not finish (a read
            // that arrives while the response is being cancelled). It stays
            // off the bus until software resumes it.
            if idle % 100 == 0 {
                // SAFETY: the registers of I3C bus 2, written from the main thread.
                let regs = unsafe { &*ast1060_pac::I3c2::ptr() };
                if (regs.i3cd054().read().bits() >> 8) & 0x3f == 0x06 {
                    // Drop what the halted transfer left in the queues, then
                    // resume, as the controller side of the driver does.
                    regs.i3cd034().write(|w| {
                        w.tx_buffer_sw_rst()
                            .set_bit()
                            .cmd_queue_sw_rst()
                            .set_bit()
                            .response_queue_sw_rst()
                            .set_bit()
                            .rx_buffer_sw_rst()
                            .set_bit()
                    });
                    while regs.i3cd034().read().bits() != 0 {}
                    regs.i3cd000().modify(|_, w| w.i3cresume().set_bit());
                    resumed += 1;
                    pw_log::info!("RESUME #{}", resumed as u32);
                }
            }
            if idle % 2_600_000 == 0 {
                // SAFETY: read-only access to the registers of I3C bus 2.
                let regs = unsafe { &*ast1060_pac::I3c2::ptr() };
                pw_log::info!(
                    "STATE handled={} ctrl={:08x} addr={:08x} evt={:08x} present={:08x} status={:08x} queue={:08x}",
                    handled as u32,
                    regs.i3cd000().read().bits() as u32,
                    regs.i3cd004().read().bits() as u32,
                    regs.i3cd038().read().bits() as u32,
                    regs.i3cd054().read().bits() as u32,
                    regs.i3cd03c().read().bits() as u32,
                    regs.i3cd04c().read().bits() as u32
                );
            }
            continue;
        };
        idle = 0;
        handled = handled.wrapping_add(1);
        match item {
            IbiWork::TargetDaAssignment => {
                ctrl.target_on_dynamic_address_assigned();
                pw_log::info!("target probe: dynamic address assigned");
            }
            IbiWork::TargetMasterWrite { len, data, .. } => {
                let frame = data.get(..usize::from(len)).unwrap_or(&[]);
                let (Some(&op), Some(&lo), Some(&hi)) = (frame.first(), frame.get(1), frame.get(2))
                else {
                    continue;
                };
                let n = usize::from(lo) | (usize::from(hi) << 8);
                if op == 2 || op == 3 || op == 4 || op == 5 {
                    match op {
                        4 => reset_queues_only(),
                        5 => {
                            let _ = ctrl.target_cancel_response();
                            restore_events();
                        }
                        _ => {
                            let result = ctrl.target_cancel_response();
                            let failed = u32::from(result.is_err());
                            pw_log::info!("CANCEL failed={}", failed as u32);
                            dump("after cancel", handled);
                        }
                    }
                }
                // Op 8: the 2 bytes after the op code are a delay in spins before
                // the response of 16 bytes is staged, as a Device that takes
                // that long to serve a write.
                let n = if op == 8 {
                    for _ in 0..n {
                        core::hint::spin_loop();
                    }
                    16
                } else {
                    n
                };
                if (op == 1 || op == 3 || op == 8) && n <= MAX_FRAME {
                    // SAFETY: only this thread touches FRAME.
                    let frame = unsafe { &mut *(&raw mut FRAME) };
                    for (i, byte) in frame.iter_mut().take(n).enumerate() {
                        *byte = i as u8;
                    }
                    if ctrl
                        .target_stage_read(frame.get(..n).unwrap_or(&[]))
                        .is_err()
                    {
                        pw_log::error!("target_stage_read refused {} bytes", n as u32);
                    } else {
                        let _ = take_target_read_done(2);
                        staged_for = Some(0);
                    }
                }
            }
            _ => {}
        }
    }
}

pub fn i3c2_irq<K: Kernel>(_k: K) {
    ast10x0_peripherals::i3c::dispatch_i3c_irq(2);
}

codegen::declare_kernel_interrupt_handlers!();

impl TargetInterface for Target {
    const NAME: &'static str = "AST10x0 I3C target probe";

    fn main() -> ! {
        if let Err(error) = run() {
            pw_log::error!("target probe stopped: {}", error as &str);
        }
        #[expect(clippy::empty_loop)]
        loop {}
    }
}

declare_target!(Target);
