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

/// Q3: what the target does after a cancel, with the next transfers.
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
    step_depth(&mut ctrl);
    step_cancel_then_stop(&mut ctrl);
    step_cancel(&mut ctrl);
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
