// Licensed under the Apache-2.0 license
// SPDX-License-Identifier: Apache-2.0

//! I3C target probe, controller side (device A): drives `target_side.rs` on
//! device B and reports the TX FIFO depth and the target after a cancel.
//! Experiment only: it prints plain text through the console backend.

#![no_std]
#![no_main]

use core::ptr::{addr_of_mut, read_volatile, write_volatile};
use core::sync::atomic::Ordering;

use ast10x0_board::{Ast10x0Board, Ast10x0BoardDescriptor};
use ast10x0_peripherals::i3c::{
    Ast1060I3c, I3cConfig, I3cController, I3cError, Ready, LAST_PRIV_XFER_STATUS,
};
use ast10x0_peripherals::scu::pinctrl;
use codegen as _;
use console_backend::console_backend_write_all;
use cortex_m::peripheral::NVIC;
use entry as _;
use kernel::Kernel;
use target_common::{declare_target, TargetInterface};

pub struct Target {}

type I3cHw = Ast1060I3c<fn(u32)>;
type Controller<'c> = I3cController<'c, I3cHw, Ready>;

const I3C_BUS: u8 = 2;
/// PID of the target: the driver derives it from the target configuration.
const KNOWN_PID: u64 = 0x07ec_a003_2000;
const DYN_ADDR: u8 = 8;
/// The cancel variant of the run: 2, 4 or 5 (see `step_variant`).
const VARIANT: u8 = 5;

const DEMCR: usize = 0xe000_edfc;
const DWT_CTRL: usize = 0xe000_1000;
const DWT_CYCCNT: usize = 0xe000_1004;
const CYCLES_PER_US: u32 = 200;

macro_rules! say {
    ($($arg:tt)*) => {{
        use core::fmt::Write as _;
        let mut line = Line { buf: [0; 160], len: 0 };
        let _ = writeln!(line, $($arg)*);
        let _ = console_backend_write_all(&line.buf[..line.len]);
    }};
}

struct Line {
    buf: [u8; 160],
    len: usize,
}

impl core::fmt::Write for Line {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let bytes = s.as_bytes();
        let n = bytes.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&bytes[..n]);
        self.len += n;
        Ok(())
    }
}

static mut RX: [u8; 600] = [0; 600];

fn rx() -> &'static mut [u8; 600] {
    // SAFETY: only the main thread touches RX, and no borrow outlives a call.
    unsafe { &mut *addr_of_mut!(RX) }
}

fn cycles() -> u32 {
    // SAFETY: DWT CYCCNT is a core register.
    unsafe { read_volatile(DWT_CYCCNT as *const u32) }
}

fn spin_us(us: u32) {
    let start = cycles();
    let wait = us * CYCLES_PER_US;
    while cycles().wrapping_sub(start) < wait {}
}

fn yield_delay(ns: u32) {
    for _ in 0..(ns / 100) {
        core::hint::spin_loop();
    }
}

fn error_code(error: &I3cError) -> u32 {
    match error {
        I3cError::Timeout => 5,
        // 200 plus the response error status: 205 is an address NACK.
        I3cError::RespError => 200 + LAST_PRIV_XFER_STATUS.load(Ordering::Relaxed),
        I3cError::AddressNack => 12,
        _ => 0xff,
    }
}

#[inline(never)]
fn build_config() -> Result<I3cConfig, &'static str> {
    let mut config = I3cConfig::new()
        .core_clk_hz(200_000_000)
        .secondary(false)
        .i2c_scl_hz(1_000_000)
        .i3c_scl_hz(12_500_000)
        .i3c_pp_scl_hi_period_ns(250)
        .i3c_pp_scl_lo_period_ns(250)
        .i3c_od_scl_hi_period_ns(0)
        .i3c_od_scl_lo_period_ns(0)
        .sda_tx_hold_ns(20);
    config.init_runtime_fields();
    config
        .validate_clock()
        .map_err(|_| "invalid clock configuration")?;
    Ok(config)
}

/// Sends `[op, n]` to the target.
#[inline(never)]
fn command(ctrl: &mut Controller<'_>, op: u8, n: usize) -> Result<(), u32> {
    let mut frame = [op, n as u8, (n >> 8) as u8];
    ctrl.priv_write(KNOWN_PID, &mut frame)
        .map_err(|error| error_code(&error))
}

/// Reads `len` bytes and returns how many came back and how many of them differ
/// from the pattern 0, 1, 2, ...
#[inline(never)]
fn read_pattern(ctrl: &mut Controller<'_>, len: usize) -> Result<(usize, usize), u32> {
    let buf = &mut rx()[..len];
    let got = ctrl
        .priv_read(KNOWN_PID, buf)
        .map_err(|error| error_code(&error))? as usize;
    let bad = rx()
        .iter()
        .take(got.min(len))
        .enumerate()
        .filter(|(i, byte)| **byte != *i as u8)
        .count();
    Ok((got, bad))
}

#[inline(never)]
fn assign_address(ctrl: &mut Controller<'_>) -> Result<(), &'static str> {
    for attempt in 0..60u32 {
        if ctrl.assign_dynamic_address(DYN_ADDR).is_ok() {
            say!("DA assigned after {} tries", attempt + 1);
            return Ok(());
        }
        spin_us(1_000_000);
    }
    Err("no dynamic address")
}

/// Q1: the largest frame that comes back intact.
#[allow(dead_code)]
#[inline(never)]
fn step_depth(ctrl: &mut Controller<'_>) {
    say!("step 1: frames of increasing length, staged then read back");
    for n in [4usize, 16, 32, 60, 64, 65, 128, 256, 259, 300, 512] {
        let write = command(ctrl, 1, n);
        spin_us(3_000);
        let read = read_pattern(ctrl, n);
        say!("DEPTH n={} write={:?} read(got,bad)={:?}", n, write, read);
        spin_us(3_000);
    }
}

/// After a cancel, a STOP from the controller's bus recovery, then the next
/// transfers.
#[allow(dead_code)]
#[inline(never)]
fn step_cancel_then_stop(ctrl: &mut Controller<'_>) {
    say!("step 4: stage, cancel, STOP from recover_bus, stage and read");
    for round in 0..5u32 {
        let stage = command(ctrl, 1, 16);
        spin_us(2_000);
        let cancel = command(ctrl, 2, 0);
        spin_us(2_000);
        let recovered = ctrl.recover_bus(9).is_ok();
        spin_us(2_000);
        // The cancel clears the event enables of the target; the controller
        // sets them again with ENEC, as the cancel test does.
        let enec = ctrl.enable_ibi(DYN_ADDR, 0xae).map_err(|e| error_code(&e));
        spin_us(2_000);
        let stage2 = command(ctrl, 1, 16);
        spin_us(2_000);
        let read2 = read_pattern(ctrl, 16);
        say!(
            "CANCEL_STOP #{} stage={:?} cancel={:?} stop={} enec={:?} stage2={:?} read2={:?}",
            round,
            stage,
            cancel,
            recovered,
            enec,
            stage2,
            read2
        );
        spin_us(2_000);
    }
}

/// What the target does after the cancel variant `op`: 2 is
/// `target_cancel_response`, 4 resets the queues without leaving the bus, 5 is
/// `target_cancel_response` followed by a restore of the event control.
#[allow(dead_code)]
#[inline(never)]
fn step_variant(ctrl: &mut Controller<'_>, op: u8) {
    say!("step V: stage, cancel variant {}, then stage and read", op);
    for round in 0..4u32 {
        let stage = command(ctrl, 1, 16);
        spin_us(2_000);
        let cancel = command(ctrl, op, 0);
        spin_us(2_000);
        let stage2 = command(ctrl, 1, 16);
        spin_us(2_000);
        let read2 = read_pattern(ctrl, 16);
        say!(
            "VARIANT {} #{} stage={:?} cancel={:?} stage2={:?} read2={:?}",
            op,
            round,
            stage,
            cancel,
            stage2,
            read2
        );
        spin_us(2_000);
    }
}

/// Failures of each transfer of a round, for each cancel variant. Variant 6 is
/// the control: the same transfers with the frame read and no cancel.
#[allow(dead_code)]
#[inline(never)]
fn step_stats(ctrl: &mut Controller<'_>) {
    say!("step S: 40 rounds of stage, cancel, stage, read for each variant");
    for op in [6u8, 2, 4, 5, 6] {
        // Failures at: stage, cancel (or read, for the control), stage again, read.
        let mut failed_at = [0u32; 4];
        let mut codes = [0u32; 4];
        for _ in 0..40 {
            if let Err(code) = command(ctrl, 1, 16) {
                failed_at[0] += 1;
                codes[0] = code;
            }
            spin_us(2_000);
            let second = if op == 6 {
                read_pattern(ctrl, 16).map(|_| ())
            } else {
                command(ctrl, op, 0)
            };
            if let Err(code) = second {
                failed_at[1] += 1;
                codes[1] = code;
            }
            spin_us(2_000);
            if let Err(code) = command(ctrl, 1, 16) {
                failed_at[2] += 1;
                codes[2] = code;
            }
            spin_us(2_000);
            if let Err(code) = read_pattern(ctrl, 16) {
                failed_at[3] += 1;
                codes[3] = code;
            }
            spin_us(2_000);
        }
        say!(
            "STATS op={} failures stage={} ({}) second={} ({}) stage2={} ({}) read2={} ({})",
            op,
            failed_at[0],
            codes[0],
            failed_at[1],
            codes[1],
            failed_at[2],
            codes[2],
            failed_at[3],
            codes[3]
        );
    }
}

/// How long the target stays silent after a cancel: write attempts every
/// millisecond until one is accepted.
#[allow(dead_code)]
#[inline(never)]
fn step_recovery(ctrl: &mut Controller<'_>) {
    say!("step R: time until the target answers again after a cancel");
    for op in [2u8, 4, 2] {
        let _ = command(ctrl, 1, 16);
        spin_us(2_000);
        let cancel = command(ctrl, op, 0);
        let start = cycles();
        let mut attempts = 0u32;
        let last = loop {
            spin_us(1_000);
            attempts += 1;
            let result = command(ctrl, 1, 16);
            if result.is_ok() || attempts >= 3000 {
                break result;
            }
        };
        spin_us(2_000);
        let read = read_pattern(ctrl, 16);
        say!(
            "RECOVERY op={} cancel={:?} first_accepted_write_after_attempts={} elapsed_ms={} last={:?} read={:?}",
            op,
            cancel,
            attempts,
            cycles().wrapping_sub(start) / (CYCLES_PER_US * 1000),
            last,
            read
        );
        spin_us(20_000);
    }
}

/// A block read with a repeated start against a target that stages its
/// response `delay` spins (about 0.77 us each) after the write. Then write
/// attempts every millisecond until one is accepted.
#[allow(dead_code)]
#[inline(never)]
fn step_early_read(ctrl: &mut Controller<'_>) {
    say!("step E: early read after a repeated start; the target stages after a delay");
    for delay in [0u16, 13, 26, 52, 104, 260, 1300] {
        for round in 0..2u32 {
            let mut select = [8u8, delay as u8, (delay >> 8) as u8];
            let sr = match ctrl.priv_write_read(KNOWN_PID, &mut select, &mut rx()[..16]) {
                Ok(len) => Ok(len),
                Err(error) => Err(error_code(&error)),
            };
            let start = cycles();
            let mut attempts = 0u32;
            let last = loop {
                spin_us(1_000);
                attempts += 1;
                let result = command(ctrl, 1, 16);
                if result.is_ok() || attempts >= 1000 {
                    break result;
                }
            };
            let accepted_ms = cycles().wrapping_sub(start) / (CYCLES_PER_US * 1000);
            spin_us(5_000);
            let read = read_pattern(ctrl, 16);
            say!(
                "EARLY delay={}spins #{} sr={:?} accepted_after_ms={} last={:?} read={:?}",
                delay,
                round,
                sr,
                accepted_ms,
                last,
                read
            );
            // Let a frame that was staged and not read expire.
            spin_us(300_000);
        }
    }
}

/// A frame staged and not read, then a write that makes the target cancel it
/// and stage another (op 3) with a read right behind the write, so that the
/// read arrives while the target cancels. Then write attempts every
/// millisecond until one is accepted.
#[allow(dead_code)]
#[inline(never)]
fn step_cancel_overlap(ctrl: &mut Controller<'_>) {
    say!("step O: a read right behind a write that cancels an unread frame");
    for round in 0..4u32 {
        let _ = command(ctrl, 1, 16);
        spin_us(2_000);
        let mut select = [3u8, 16, 0];
        let sr = match ctrl.priv_write_read(KNOWN_PID, &mut select, &mut rx()[..16]) {
            Ok(len) => Ok(len),
            Err(error) => Err(error_code(&error)),
        };
        let start = cycles();
        let mut attempts = 0u32;
        let last = loop {
            spin_us(1_000);
            attempts += 1;
            let result = command(ctrl, 1, 16);
            if result.is_ok() || attempts >= 3000 {
                break result;
            }
        };
        let accepted_ms = cycles().wrapping_sub(start) / (CYCLES_PER_US * 1000);
        spin_us(5_000);
        let read = read_pattern(ctrl, 16);
        // Frames staged and not read expire after 100 ms; then a fresh block read.
        spin_us(250_000);
        let stage_again = command(ctrl, 1, 16);
        spin_us(3_000);
        let read_again = read_pattern(ctrl, 16);
        say!(
            "OVERLAP #{} sr={:?} accepted_after_ms={} last={:?} read={:?} later stage={:?} read={:?}",
            round,
            sr,
            accepted_ms,
            last,
            read,
            stage_again,
            read_again
        );
        spin_us(300_000);
    }
}

/// The cancel race of the Device image with the small target: a frame staged
/// and not read, then a write that cancels it and stages another (op 3), and a
/// read `gap` microseconds after that write, as separate transfers. Afterwards,
/// whether the target accepts a write.
#[allow(dead_code)]
#[inline(never)]
fn step_cancel_race(ctrl: &mut Controller<'_>) {
    say!("step C: stage, write that cancels and stages, read after a gap");
    for gap_us in [0u32, 5, 10, 20, 50, 200, 2_000, 12_000] {
        let _ = command(ctrl, 1, 16);
        spin_us(500);
        let write = command(ctrl, 3, 8);
        spin_us(gap_us);
        let read = read_pattern(ctrl, 8);
        let start = cycles();
        let mut attempts = 0u32;
        let last = loop {
            spin_us(1_000);
            attempts += 1;
            let result = command(ctrl, 1, 16);
            if result.is_ok() || attempts >= 300 {
                break result;
            }
        };
        let accepted_ms = cycles().wrapping_sub(start) / (CYCLES_PER_US * 1000);
        spin_us(300_000);
        let fresh_stage = command(ctrl, 1, 16);
        spin_us(3_000);
        let fresh_read = read_pattern(ctrl, 16);
        say!(
            "RACE gap={}us write={:?} read={:?} accepted_after_ms={} last={:?} fresh stage={:?} read={:?}",
            gap_us,
            write,
            read,
            accepted_ms,
            last,
            fresh_stage,
            fresh_read
        );
    }
}

/// The cancel race at the pace of the Device image test: no pause between
/// rounds. Then how long the target needs to accept a write.
#[inline(never)]
fn step_hammer(ctrl: &mut Controller<'_>) {
    say!("step H: 100 rounds of stage, cancel-and-stage, read, with no pause");
    let (mut write_failed, mut read_ok) = (0u32, 0u32);
    for _ in 0..100 {
        let _ = command(ctrl, 1, 16);
        spin_us(500);
        if command(ctrl, 3, 8).is_err() {
            write_failed += 1;
        }
        spin_us(20);
        if read_pattern(ctrl, 8).is_ok() {
            read_ok += 1;
        }
        spin_us(2_000);
        let _ = read_pattern(ctrl, 8);
        spin_us(2_000);
    }
    // No traffic for a while: does the target come back on its own?
    spin_us(1_000_000);
    let after_quiet = command(ctrl, 1, 16);
    let start = cycles();
    let mut attempts = 0u32;
    let last = loop {
        spin_us(1_000);
        attempts += 1;
        let result = command(ctrl, 1, 16);
        if result.is_ok() || attempts >= 5_000 {
            break result;
        }
    };
    let accepted_ms = cycles().wrapping_sub(start) / (CYCLES_PER_US * 1000);
    spin_us(300_000);
    say!("HAMMER first write after 1 s of quiet: {:?}", after_quiet);
    let fresh_stage = command(ctrl, 1, 16);
    spin_us(3_000);
    let fresh_read = read_pattern(ctrl, 16);
    say!(
        "HAMMER write_failed={} read_ok={} accepted_after_ms={} last={:?} fresh stage={:?} read={:?}",
        write_failed,
        read_ok,
        accepted_ms,
        last,
        fresh_stage,
        fresh_read
    );
}

/// Q3: what the target does after a cancel, with the next transfers.
#[allow(dead_code)]
#[inline(never)]
fn step_cancel(ctrl: &mut Controller<'_>) {
    say!("step 2: stage, cancel, then stage and read again");
    for round in 0..5u32 {
        let stage = command(ctrl, 1, 16);
        spin_us(2_000);
        let cancel = command(ctrl, 2, 0);
        spin_us(2_000);
        let read_after_cancel = read_pattern(ctrl, 16);
        let stage2 = command(ctrl, 1, 16);
        spin_us(2_000);
        let read2 = read_pattern(ctrl, 16);
        say!(
            "CANCEL #{} stage={:?} cancel={:?} read_after_cancel={:?} stage2={:?} read2={:?}",
            round,
            stage,
            cancel,
            read_after_cancel,
            stage2,
            read2
        );
        spin_us(2_000);
    }
    say!("step 3: stage, then cancel and stage in 1 write (what serve_private_write does)");
    for round in 0..5u32 {
        let stage = command(ctrl, 1, 16);
        spin_us(2_000);
        let again = command(ctrl, 3, 8);
        spin_us(2_000);
        let read = read_pattern(ctrl, 8);
        say!(
            "CANCEL_STAGE #{} stage={:?} cancel_stage={:?} read={:?}",
            round,
            stage,
            again,
            read
        );
        spin_us(2_000);
    }
}

#[inline(never)]
fn run() -> Result<(), &'static str> {
    let board = Ast10x0Board::new(Ast10x0BoardDescriptor {
        pinctrl_groups: &[pinctrl::PINCTRL_HVI3C2],
        i2c_buses: &[],
    });
    // SAFETY: single call at boot with exclusive access to the board.
    unsafe { board.init() }.map_err(|_| "board init failed")?;

    // SAFETY: core debug registers.
    unsafe {
        write_volatile(
            DEMCR as *mut u32,
            read_volatile(DEMCR as *const u32) | (1 << 24),
        );
        write_volatile(
            DWT_CTRL as *mut u32,
            read_volatile(DWT_CTRL as *const u32) | 1,
        );
    }

    let mut config = build_config()?;
    // SAFETY: the probe owns I3C bus 2.
    let hw = unsafe { I3cHw::new(I3C_BUS, yield_delay) }.ok_or("invalid I3C bus index")?;
    let mut ctrl = I3cController::new(hw, &mut config)
        .start()
        .map_err(|_| "controller start failed")?;
    // SAFETY: the handler is registered and the hardware is initialized.
    unsafe { NVIC::unmask(ast1060_pac::Interrupt::i3c2) };
    ctrl.attach_i3c_dev(KNOWN_PID, DYN_ADDR, 0)
        .map_err(|_| "attach_i3c_dev failed")?;

    assign_address(&mut ctrl)?;
    spin_us(200_000);
    step_hammer(&mut ctrl);
    let _ = VARIANT;
    Ok(())
}

pub fn i3c2_irq<K: Kernel>(_k: K) {
    ast10x0_peripherals::i3c::dispatch_i3c_irq(2);
}

codegen::declare_kernel_interrupt_handlers!();

impl TargetInterface for Target {
    const NAME: &'static str = "AST10x0 I3C target probe (controller)";

    fn main() -> ! {
        let sentinel: &[u8] = match run() {
            Ok(()) => b"TEST_RESULT:PASS\n",
            Err(error) => {
                say!("target probe failed: {}", error);
                b"TEST_RESULT:FAIL\n"
            }
        };
        let _ = console_backend_write_all(sentinel);
        #[expect(clippy::empty_loop)]
        loop {}
    }
}

declare_target!(Target);
