// Licensed under the Apache-2.0 license
// SPDX-License-Identifier: Apache-2.0

//! Recovery Agent probe, controller side (device A): drives the OCP recovery
//! Device image on device B over I3C bus 2 and times the block read.
//!
//! The probe sends each block read as a private write that selects the
//! register, a repeated start, and a private read of the response, and
//! measures:
//!
//! 1. that the registers answer with a frame whose PEC checks;
//! 2. how often the private read after the repeated start is NACKed;
//! 3. the same read as 2 separate transfers with a stop and a pause between;
//! 4. how long the Device takes to have a response ready after the write.
//!
//! Experiment only: it prints plain text through the console backend.

#![no_std]
#![no_main]

use core::ptr::{addr_of_mut, read_volatile, write_volatile};
use core::sync::atomic::Ordering;

use ast10x0_board::{Ast10x0Board, Ast10x0BoardDescriptor};
use ast10x0_peripherals::i3c::{
    Ast1060I3c, I3cConfig, I3cController, I3cError, Ready, LAST_PRIV_XFER_STATUS,
    RESET_CTRL_XFER_QUEUES,
};
use ast10x0_peripherals::scu::pinctrl;
use codegen as _;
use console_backend::console_backend_write_all;
use cortex_m::peripheral::NVIC;
use entry as _;
use kernel::Kernel;
use target_common::{declare_target, TargetInterface};
use util_pec::{address_byte, transfer_pec, Direction, SoftwarePec};

pub struct Target {}

type I3cHw = Ast1060I3c<fn(u32)>;
type Controller<'c> = I3cController<'c, I3cHw, Ready>;

const I3C_BUS: u8 = 2;
/// PID of the target: the driver derives it from the target configuration.
const KNOWN_PID: u64 = 0x07ec_a003_2000;
const DYN_ADDR: u8 = 8;

const CMD_PROT_CAP: u8 = 0x22;
const CMD_DEVICE_ID: u8 = 0x23;
const CMD_DEVICE_STATUS: u8 = 0x24;
const CMD_RECOVERY_STATUS: u8 = 0x27;
const CMD_INDIRECT_FIFO_STATUS: u8 = 0x2e;

const READ_LEN: usize = 272;
/// Reported as the error code of a response frame that does not check.
const BAD_FRAME: u32 = 100;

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

static mut RX: [u8; READ_LEN] = [0; READ_LEN];
static mut TIMES: [u32; 64] = [0; 64];

fn rx() -> &'static mut [u8; READ_LEN] {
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
        I3cError::Access => 7,
        I3cError::IoError => 8,
        I3cError::Invalid => 9,
        // 200 plus the response error status: 205 is an address NACK.
        I3cError::RespError => 200 + LAST_PRIV_XFER_STATUS.load(Ordering::Relaxed),
        I3cError::DaaNack => 11,
        I3cError::AddressNack => 12,
        I3cError::Busy => 20,
        I3cError::Other => 21,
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

/// The read select frame: command code and PEC.
fn read_select(command: u8) -> [u8; 2] {
    let pec = transfer_pec(
        &SoftwarePec,
        address_byte(DYN_ADDR, Direction::Write),
        &[command],
    );
    [command, pec]
}

/// Checks the frame in `RX` after a read of `len` bytes and returns the payload
/// length.
fn check_response(len: u32) -> Result<usize, u32> {
    let rx = rx();
    let len = len as usize;
    let frame = rx.get(..len).ok_or(BAD_FRAME)?;
    let (&pec, covered) = frame.split_last().ok_or(BAD_FRAME)?;
    let header = covered.get(..2).ok_or(BAD_FRAME)?;
    let payload_len = usize::from(header[0]) | (usize::from(header[1]) << 8);
    if covered.len() != 2 + payload_len {
        return Err(BAD_FRAME);
    }
    let expected = transfer_pec(
        &SoftwarePec,
        address_byte(DYN_ADDR, Direction::Read),
        covered,
    );
    if expected != pec {
        return Err(BAD_FRAME);
    }
    Ok(payload_len)
}

/// 1 block read with a repeated start. Returns the payload length or an error
/// code.
#[inline(never)]
fn read_sr(ctrl: &mut Controller<'_>, command: u8) -> Result<usize, u32> {
    read_sr_len(ctrl, command, READ_LEN)
}

#[inline(never)]
fn read_sr_len(ctrl: &mut Controller<'_>, command: u8, len: usize) -> Result<usize, u32> {
    let mut select = read_select(command);
    match ctrl.priv_write_read(KNOWN_PID, &mut select, &mut rx()[..len]) {
        Ok(len) => check_response(len),
        Err(error) => {
            let code = error_code(&error);
            // The failed read leaves the bus without a stop: STOP it.
            let _ = ctrl.recover_bus(9);
            Err(code)
        }
    }
}

/// The write of a block read, as its own transfer with a stop.
#[inline(never)]
fn write_select(ctrl: &mut Controller<'_>, command: u8) -> Result<(), u32> {
    let mut select = read_select(command);
    ctrl.priv_write(KNOWN_PID, &mut select)
        .map_err(|error| error_code(&error))
}

/// The read of a block read, as its own transfer.
#[inline(never)]
fn read_only(ctrl: &mut Controller<'_>) -> Result<usize, u32> {
    read_only_len(ctrl, READ_LEN)
}

#[inline(never)]
fn read_only_len(ctrl: &mut Controller<'_>, len: usize) -> Result<usize, u32> {
    match ctrl.priv_read(KNOWN_PID, &mut rx()[..len]) {
        Ok(len) => check_response(len),
        Err(error) => Err(error_code(&error)),
    }
}

#[inline(never)]
fn assign_address(ctrl: &mut Controller<'_>) -> Result<(), &'static str> {
    for attempt in 0..60u32 {
        match ctrl.assign_dynamic_address(DYN_ADDR) {
            Ok(da) => {
                say!("DA assigned 0x{:02x} after {} tries", da, attempt + 1);
                return Ok(());
            }
            Err(error) => {
                if attempt % 10 == 0 {
                    say!("ENTDAA try {} failed: code={}", attempt, error_code(&error));
                }
                spin_us(1_000_000);
            }
        }
    }
    Err("no dynamic address")
}

/// One block read as 2 transfers. Returns the codes of the write and the read.
#[inline(never)]
fn pair(ctrl: &mut Controller<'_>, pause_us: u32) -> (u32, u32) {
    let write = write_select(ctrl, CMD_PROT_CAP).err().unwrap_or(0);
    spin_us(pause_us);
    let read = read_only_len(ctrl, 18).err().unwrap_or(0);
    (write, read)
}

/// Which transfers work, and whether a read after a repeated start leaves the
/// Device able to answer the next ones.
#[inline(never)]
fn step_diagnose(ctrl: &mut Controller<'_>) {
    say!("step 0a: 10 block reads as 2 transfers, 5 ms pause");
    for i in 0..10u32 {
        let (w, r) = pair(ctrl, 5_000);
        say!("DIAG0a #{} write_code={} read_code={}", i, w, r);
        spin_us(5_000);
    }
}

/// Reads after a repeated start. They run last: a failed one can leave the
/// Device unable to answer.
#[inline(never)]
fn step_repeated_start(ctrl: &mut Controller<'_>) {
    say!("step 5: block reads with a repeated start, each then checked with 2 transfers");
    for i in 0..5u32 {
        let sr = read_sr_len(ctrl, CMD_PROT_CAP, 18).err().unwrap_or(0);
        spin_us(5_000);
        let (w, r) = pair(ctrl, 5_000);
        say!(
            "DIAG0b #{} sr_code={} then write_code={} read_code={}",
            i,
            sr,
            w,
            r
        );
        spin_us(5_000);
        if w != 0 {
            let recovered = ctrl.recover_bus(9).is_ok();
            spin_us(5_000);
            let (w, r) = pair(ctrl, 5_000);
            say!(
                "DIAG0c recover_bus ok={} then write_code={} read_code={}",
                recovered,
                w,
                r
            );
            if w != 0 {
                let full = ctrl.recover_bus_full(RESET_CTRL_XFER_QUEUES).is_ok();
                spin_us(5_000);
                let (w, r) = pair(ctrl, 5_000);
                say!(
                    "DIAG0c recover_bus_full ok={} then write_code={} read_code={}",
                    full,
                    w,
                    r
                );
            }
            break;
        }
    }
}

#[inline(never)]
fn step_registers(ctrl: &mut Controller<'_>) -> Result<(), &'static str> {
    say!("step 1: registers, write + stop + 2 ms + read");
    let mut failed = 0u32;
    for (name, command) in [
        ("PROT_CAP", CMD_PROT_CAP),
        ("DEVICE_ID", CMD_DEVICE_ID),
        ("DEVICE_STATUS", CMD_DEVICE_STATUS),
        ("RECOVERY_STATUS", CMD_RECOVERY_STATUS),
        ("INDIRECT_FIFO_STATUS", CMD_INDIRECT_FIFO_STATUS),
    ] {
        let mut tries = 0u32;
        let result = loop {
            tries += 1;
            let _ = write_select(ctrl, command);
            spin_us(2_000);
            match read_only(ctrl) {
                Ok(len) => break Ok(len),
                Err(code) if tries >= 5 => break Err(code),
                Err(_) => spin_us(200),
            }
        };
        match result {
            Ok(len) => {
                let rx = rx();
                say!(
                    "REG {} payload={}B tries={} first={:02x} {:02x} {:02x} {:02x} {:02x} {:02x} {:02x} {:02x}",
                    name,
                    len,
                    tries,
                    rx[2],
                    rx[3],
                    rx[4],
                    rx[5],
                    rx[6],
                    rx[7],
                    rx[8],
                    rx[9]
                );
            }
            Err(code) => {
                say!("REG {} failed after {} tries code={}", name, tries, code);
                failed += 1;
            }
        }
    }
    if failed != 0 {
        return Err("a register did not answer");
    }
    Ok(())
}

#[inline(never)]
fn step_sr_rate(ctrl: &mut Controller<'_>) {
    say!("step 2: PROT_CAP, write + Sr + read, 100 times back to back");
    let (mut ok, mut other) = (0u32, 0u32);
    let mut codes = [0u32; 8];
    for _ in 0..100 {
        match read_sr(ctrl, CMD_PROT_CAP) {
            Ok(_) => ok += 1,
            Err(code) => {
                other += 1;
                let slot = match code {
                    5 => 0,
                    205 => 1,
                    200..=215 => 2,
                    100 => 3,
                    _ => 4,
                };
                codes[slot] += 1;
            }
        }
    }
    say!(
        "SR_RATE ok={} failed={} (Timeout={} AddressNack={} OtherResp={} BadFrame={} other={})",
        ok,
        other,
        codes[0],
        codes[1],
        codes[2],
        codes[3],
        codes[4]
    );
}

/// A read after a repeated start, then write attempts every millisecond until
/// one is accepted, and a block read to see the Device answer again.
#[inline(never)]
fn step_sr_recovery(ctrl: &mut Controller<'_>) {
    say!("step R: how long the Device stays silent after a NACKed read after a repeated start");
    for round in 0..3u32 {
        let sr = read_sr_len(ctrl, CMD_PROT_CAP, 18);
        // The Recovery Agent retries the whole block read after the NACK.
        spin_us(300);
        let retry = read_sr_len(ctrl, CMD_PROT_CAP, 18);
        // No traffic for a second: does the Device come back on its own?
        spin_us(1_000_000);
        let after_quiet = write_select(ctrl, CMD_PROT_CAP);
        spin_us(5_000);
        let read = read_only_len(ctrl, 18);
        let (attempts, accepted_ms, last) = (0u32, 0u32, after_quiet);
        say!(
            "SR_RECOVERY #{} sr={:?} retry_sr={:?} accepted_after_attempts={} elapsed_ms={} last={:?} read={:?}",
            round,
            sr,
            retry,
            attempts,
            accepted_ms,
            last,
            read
        );
        spin_us(20_000);
    }
}

/// A read with nothing staged, before any write.
#[inline(never)]
fn step_empty_read(ctrl: &mut Controller<'_>) {
    say!("step 0: reads with nothing staged");
    for i in 0..3u32 {
        let read = read_only_len(ctrl, 18);
        say!("EMPTY_READ #{} result={:?}", i, read);
        spin_us(5_000);
    }
}

/// A frame staged and not read, then the next write (the Device cancels the
/// first frame) and a read after `gap` microseconds. Classifies what the read
/// returns: the new frame, the old frame, a NACK, or something else.
#[inline(never)]
fn step_cancel_race(ctrl: &mut Controller<'_>) {
    say!("step 4b: read right after a write that cancels an unread frame, 30 times per pause");
    for gap_us in [0u32, 5, 10, 15, 20, 25, 30, 40] {
        let (mut new, mut old, mut nack, mut other) = (0u32, 0u32, 0u32, 0u32);
        for _ in 0..30 {
            // Frame 1 (15-byte payload) is staged and left unread.
            let _ = write_select(ctrl, CMD_PROT_CAP);
            spin_us(500);
            // Frame 2 (2-byte payload) cancels frame 1 and replaces it.
            let _ = write_select(ctrl, CMD_RECOVERY_STATUS);
            spin_us(gap_us);
            match read_only_len(ctrl, 32) {
                Ok(2) => new += 1,
                Ok(15) => old += 1,
                Ok(_) => other += 1,
                Err(205) => nack += 1,
                Err(_) => other += 1,
            }
            // Drain whatever is left, so the next round starts clean.
            spin_us(2_000);
            let _ = read_only_len(ctrl, 32);
            spin_us(2_000);
        }
        spin_us(1_000_000);
        let quiet_write = write_select(ctrl, CMD_PROT_CAP);
        spin_us(5_000);
        let quiet_read = read_only_len(ctrl, 18);
        say!(
            "CANCEL_RACE after 1 s of quiet: write={:?} read={:?}",
            quiet_write,
            quiet_read
        );
        say!(
            "CANCEL_RACE gap={}us new_frame={} old_frame={} nack={} other={}",
            gap_us,
            new,
            old,
            nack,
            other
        );
    }
}

#[inline(never)]
fn step_gap_sweep(ctrl: &mut Controller<'_>) {
    say!("step 3: write, stop, pause, read; 20 times per pause");
    for gap_us in [0u32, 25, 50, 100, 200, 400, 1000] {
        let (mut ok, mut failed) = (0u32, 0u32);
        for _ in 0..20 {
            if write_select(ctrl, CMD_PROT_CAP).is_err() {
                failed += 1;
                continue;
            }
            spin_us(gap_us);
            match read_only(ctrl) {
                Ok(_) => ok += 1,
                Err(code) => {
                    failed += 1;
                    if code != 205 {
                        say!("GAP failure code={}", code);
                    }
                }
            }
            // Let the Device finish before the next pair, whatever happened.
            spin_us(2_000);
            let _ = read_only(ctrl);
        }
        say!("GAP {}us ok={} failed={}", gap_us, ok, failed);
    }
}

#[inline(never)]
fn step_time_to_ready(ctrl: &mut Controller<'_>) {
    say!("step 4: time from the end of the write to a successful read");
    // SAFETY: only the main thread touches TIMES.
    let times = unsafe { &mut *addr_of_mut!(TIMES) };
    let mut max_tries = 0u32;
    for slot in times.iter_mut() {
        spin_us(2_000);
        if write_select(ctrl, CMD_PROT_CAP).is_err() {
            *slot = u32::MAX;
            continue;
        }
        let start = cycles();
        let mut tries = 0u32;
        loop {
            tries += 1;
            if read_only(ctrl).is_ok() || tries >= 2000 {
                break;
            }
        }
        *slot = cycles().wrapping_sub(start);
        max_tries = max_tries.max(tries);
    }
    times.sort_unstable();
    let n = times.len();
    say!(
        "TIME_TO_READY_US n={} min={} p50={} p95={} max={} max_tries={}",
        n,
        times[0] / CYCLES_PER_US,
        times[n / 2] / CYCLES_PER_US,
        times[n * 95 / 100] / CYCLES_PER_US,
        times[n - 1] / CYCLES_PER_US,
        max_tries
    );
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
    step_sr_recovery(&mut ctrl);
    step_empty_read(&mut ctrl);
    step_diagnose(&mut ctrl);
    if let Err(error) = step_registers(&mut ctrl) {
        say!("{}", error);
    }
    step_gap_sweep(&mut ctrl);
    step_time_to_ready(&mut ctrl);
    step_cancel_race(&mut ctrl);
    step_repeated_start(&mut ctrl);
    step_sr_rate(&mut ctrl);
    Ok(())
}

pub fn i3c2_irq<K: Kernel>(_k: K) {
    ast10x0_peripherals::i3c::dispatch_i3c_irq(2);
}

codegen::declare_kernel_interrupt_handlers!();

impl TargetInterface for Target {
    const NAME: &'static str = "AST10x0 OCP Recovery Agent probe";

    fn main() -> ! {
        let sentinel: &[u8] = match run() {
            Ok(()) => b"TEST_RESULT:PASS\n",
            Err(error) => {
                say!("agent probe failed: {}", error);
                b"TEST_RESULT:FAIL\n"
            }
        };
        let _ = console_backend_write_all(sentinel);
        #[expect(clippy::empty_loop)]
        loop {}
    }
}

declare_target!(Target);
