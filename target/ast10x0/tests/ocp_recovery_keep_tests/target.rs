// Licensed under the Apache-2.0 license
// SPDX-License-Identifier: Apache-2.0

//! Keep-frame tests, controller side (device A): the 7 tests chrysh listed for
//! the OCP recovery Device image that keeps the staged frame for a repeated
//! read select. The Device logs `Kept` and `Cancels` after a quiet moment.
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
use util_pec::{address_byte, transfer_pec, Direction, SoftwarePec};

pub struct Target {}

type I3cHw = Ast1060I3c<fn(u32)>;
type Controller<'c> = I3cController<'c, I3cHw, Ready>;

const I3C_BUS: u8 = 2;
/// Run tests 1 to 5 as well as 6 and 7.
const RUN_ALL: bool = false;
/// Run test 6 before test 7.
const RUN_T6: bool = false;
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
static mut TX: [u8; 80] = [0; 80];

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
#[allow(dead_code)]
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
#[allow(dead_code)]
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

fn tx() -> &'static mut [u8; 80] {
    // SAFETY: only the main thread touches TX, and no borrow outlives a call.
    unsafe { &mut *addr_of_mut!(TX) }
}

/// The payload length of the response of each register the tests read.
fn expected_len(command: u8) -> usize {
    match command {
        CMD_PROT_CAP => 15,
        CMD_DEVICE_ID => 24,
        CMD_DEVICE_STATUS => 7,
        CMD_RECOVERY_STATUS => 2,
        CMD_INDIRECT_FIFO_STATUS => 20,
        _ => 0,
    }
}

const CMD_RECOVERY_CTRL: u8 = 0x26;
const CMD_INDIRECT_FIFO_CTRL: u8 = 0x2d;
const CMD_INDIRECT_FIFO_DATA: u8 = 0x2f;

/// A write frame: command, length, payload, PEC. Returns the error code.
#[inline(never)]
fn write_frame(ctrl: &mut Controller<'_>, command: u8, payload: &[u8]) -> Result<(), u32> {
    let tx = tx();
    let n = payload.len();
    tx[0] = command;
    tx[1] = n as u8;
    tx[2] = (n >> 8) as u8;
    tx[3..3 + n].copy_from_slice(payload);
    let pec = transfer_pec(
        &SoftwarePec,
        address_byte(DYN_ADDR, Direction::Write),
        &tx[..3 + n],
    );
    tx[3 + n] = pec;
    ctrl.priv_write(KNOWN_PID, &mut tx[..4 + n])
        .map_err(|error| error_code(&error))
}

/// A block read as 2 transfers. Returns the payload length.
#[inline(never)]
fn block_pair(ctrl: &mut Controller<'_>, command: u8, pause_us: u32) -> Result<usize, u32> {
    write_select(ctrl, command)?;
    spin_us(pause_us);
    read_only_len(ctrl, 64)
}

/// A block read as 2 transfers, right when the payload is the register's.
fn pair_ok(ctrl: &mut Controller<'_>, command: u8, pause_us: u32) -> bool {
    matches!(block_pair(ctrl, command, pause_us), Ok(len) if len == expected_len(command))
}

/// The tally of a test.
struct Tally {
    pass: u32,
    fail: u32,
}

impl Tally {
    fn new() -> Self {
        Self { pass: 0, fail: 0 }
    }

    fn record(&mut self, ok: bool) {
        if ok {
            self.pass += 1;
        } else {
            self.fail += 1;
        }
    }
}

fn begin(n: u32, what: &str) {
    // A quiet moment, so that the Device logs `Kept` and `Cancels`.
    spin_us(6_000_000);
    say!("TEST {} BEGIN {}", n, what);
}

fn end(n: u32, tally: &Tally) {
    say!("TEST {} END pass={} fail={}", n, tally.pass, tally.fail);
}

/// Test 1: a NACKed block read with a repeated start, the retry of it at once,
/// then a read of another register.
#[inline(never)]
fn test1(ctrl: &mut Controller<'_>, gap_us: u32, n: u32, what: &str) {
    begin(n, what);
    let mut tally = Tally::new();
    for round in 0..20u32 {
        let first = read_sr_len(ctrl, CMD_PROT_CAP, 64);
        spin_us(gap_us);
        let retry = read_sr_len(ctrl, CMD_PROT_CAP, 64);
        spin_us(5_000);
        let other = block_pair(ctrl, CMD_DEVICE_ID, 2_000);
        let ok = matches!(retry, Ok(15)) && matches!(other, Ok(24));
        tally.record(ok);
        say!(
            "T{} #{} first={:?} retry={:?} other={:?}",
            n,
            round,
            first,
            retry,
            other
        );
        spin_us(30_000);
    }
    end(n, &tally);
}

/// Test 2: rounds that switch between 2 registers, with a stop and a pause of
/// 100 us, no retry.
#[inline(never)]
fn test2(ctrl: &mut Controller<'_>) {
    begin(2, "switch between 2 registers, no retry");
    let mut tally = Tally::new();
    for round in 0..200u32 {
        let command = if round % 2 == 0 {
            CMD_PROT_CAP
        } else {
            CMD_DEVICE_ID
        };
        tally.record(pair_ok(ctrl, command, 100));
        spin_us(2_000);
    }
    end(2, &tally);
}

/// Test 3: a failed `INDIRECT_FIFO_STATUS` read, a chunk, a pause above 9 ms,
/// then the same read select. Reports the write index.
#[inline(never)]
fn test3(ctrl: &mut Controller<'_>) {
    begin(
        3,
        "failed FIFO status read, chunk, pause of 12 ms, same read select",
    );
    let mut tally = Tally::new();
    for round in 0..10u32 {
        let chunk_len = 5 + round as usize % 4 * 8; // 5, 13, 21, 29 bytes
        let announce = [0u8, 1, 64, 0, 0, 0];
        let setup = write_frame(ctrl, CMD_INDIRECT_FIFO_CTRL, &announce);
        spin_us(30_000);
        let first = read_sr_len(ctrl, CMD_INDIRECT_FIFO_STATUS, 64);
        let chunk = [0xa5u8; 32];
        let write = write_frame(ctrl, CMD_INDIRECT_FIFO_DATA, &chunk[..chunk_len]);
        spin_us(12_000);
        let status = block_pair(ctrl, CMD_INDIRECT_FIFO_STATUS, 2_000);
        let write_index = u32::from_le_bytes([rx()[6], rx()[7], rx()[8], rx()[9]]);
        let expected_index = (chunk_len as u32).div_ceil(4);
        let ok = matches!(status, Ok(20)) && write_index == expected_index;
        tally.record(ok);
        say!(
            "T3 #{} chunk={}B setup={:?} first={:?} write={:?} status={:?} write_index={} expected={}",
            round, chunk_len, setup, first, write, status, write_index, expected_index
        );
        spin_us(30_000);
    }
    end(3, &tally);
}

/// Test 4: a full push of an image up to the activation.
#[inline(never)]
fn test4(ctrl: &mut Controller<'_>) {
    begin(4, "full push and activation");
    const IMAGE_BYTES: usize = 600;
    let mut retries = 0u32;
    let mut failed_chunks = 0u32;
    let entries = (IMAGE_BYTES / 4) as u32;
    let mut announce = [0u8; 6];
    announce[1] = 1;
    announce[2..6].copy_from_slice(&entries.to_le_bytes());
    let mut send = |ctrl: &mut Controller<'_>, command: u8, payload: &[u8]| -> bool {
        for _ in 0..20 {
            if write_frame(ctrl, command, payload).is_ok() {
                return true;
            }
            retries += 1;
            spin_us(3_000);
        }
        false
    };
    let mut ok = send(ctrl, CMD_INDIRECT_FIFO_CTRL, &announce);
    spin_us(3_000);
    let chunk = [0x5au8; 60];
    let mut sent = 0usize;
    while ok && sent < IMAGE_BYTES {
        let n = chunk.len().min(IMAGE_BYTES - sent);
        if !send(ctrl, CMD_INDIRECT_FIFO_DATA, &chunk[..n]) {
            failed_chunks += 1;
            ok = false;
        }
        sent += n;
        spin_us(3_000);
    }
    let activation = send(ctrl, CMD_RECOVERY_CTRL, &[0x00, 0x01, 0x0f]);
    let mut tally = Tally::new();
    tally.record(ok && activation);
    say!(
        "T4 sent={}B retries={} failed_chunks={} activation_written={}",
        sent,
        retries,
        failed_chunks,
        activation
    );
    end(4, &tally);
}

/// The response word the target gets for a full read and for a read that stops
/// after 2 bytes, one after the other, each followed by a quiet moment so that
/// the Device logs it.
#[inline(never)]
fn response_words(ctrl: &mut Controller<'_>) {
    say!("RESPONSE_WORDS: a full read (18 bytes), then a read that stops after 2 bytes");
    let _ = write_select(ctrl, CMD_PROT_CAP);
    spin_us(2_000);
    let full = read_only_len(ctrl, 18);
    say!("RESPONSE_WORDS full read={:?}", full);
    spin_us(3_000_000);
    let _ = write_select(ctrl, CMD_PROT_CAP);
    spin_us(2_000);
    let short = ctrl
        .priv_read(KNOWN_PID, &mut rx()[..2])
        .map_err(|e| error_code(&e));
    say!("RESPONSE_WORDS short read={:?}", short);
    spin_us(3_000_000);
}

/// Test 6: read 2 bytes of a frame, stop, repeat the same read select, or send a
/// different one.
#[inline(never)]
fn test6(ctrl: &mut Controller<'_>) {
    begin(
        6,
        "read 2 bytes of a frame, stop, then repeat or change the select",
    );
    let mut tally = Tally::new();
    for (name, second) in [("same", CMD_PROT_CAP), ("different", CMD_DEVICE_ID)] {
        for round in 0..5u32 {
            let _ = write_select(ctrl, CMD_PROT_CAP);
            spin_us(2_000);
            // The controller reads 2 bytes and stops.
            let short = ctrl
                .priv_read(KNOWN_PID, &mut rx()[..2])
                .map_err(|e| error_code(&e));
            let head = (rx()[0], rx()[1]);
            spin_us(2_000);
            let _ = write_select(ctrl, second);
            spin_us(2_000);
            let retry = read_only_len(ctrl, 64);
            let r = rx();
            let ok = matches!(retry, Ok(len) if len == expected_len(second));
            tally.record(ok);
            say!(
                "T6 {} #{} short={:?} head={:02x} {:02x} retry={:?} first_bytes={:02x} {:02x} {:02x} {:02x}",
                name, round, short, head.0, head.1, retry, r[0], r[1], r[2], r[3]
            );
            spin_us(30_000);
        }
    }
    end(6, &tally);
}

/// Test 7: the Recovery Agent starts again at `PROT_CAP` while a `DEVICE_STATUS`
/// frame is unread.
#[inline(never)]
fn test7(ctrl: &mut Controller<'_>) {
    begin(
        7,
        "failed DEVICE_STATUS read after RECOVERY_CTRL, then PROT_CAP",
    );
    let mut tally = Tally::new();
    for round in 0..5u32 {
        let ctrl_write = write_frame(ctrl, CMD_RECOVERY_CTRL, &[0x00, 0x01, 0x0f]);
        spin_us(5_000);
        let failed = read_sr_len(ctrl, CMD_DEVICE_STATUS, 64);
        spin_us(5_000);
        let prot_cap = block_pair(ctrl, CMD_PROT_CAP, 2_000);
        let ok = matches!(prot_cap, Ok(15));
        tally.record(ok);
        say!(
            "T7 #{} ctrl_write={:?} status_read={:?} prot_cap={:?}",
            round,
            ctrl_write,
            failed,
            prot_cap
        );
        spin_us(30_000);
    }
    end(7, &tally);
}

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
    spin_us(500_000);
    if RUN_ALL {
        test1(
            &mut ctrl,
            0,
            1,
            "NACKed Sr read, retry at once, another register",
        );
        test2(&mut ctrl);
        test3(&mut ctrl);
        test4(&mut ctrl);
        test1(
            &mut ctrl,
            1_000_000,
            5,
            "NACKed Sr read, retry after 1 s, another register",
        );
    }
    if RUN_T6 {
        response_words(&mut ctrl);
        test6(&mut ctrl);
    }
    test7(&mut ctrl);
    spin_us(6_000_000);
    Ok(())
}

pub fn i3c2_irq<K: Kernel>(_k: K) {
    ast10x0_peripherals::i3c::dispatch_i3c_irq(2);
}

codegen::declare_kernel_interrupt_handlers!();

impl TargetInterface for Target {
    const NAME: &'static str = "AST10x0 OCP keep-frame tests";

    fn main() -> ! {
        let sentinel: &[u8] = match run() {
            Ok(()) => b"TEST_RESULT:PASS\n",
            Err(error) => {
                say!("keep tests failed: {}", error);
                b"TEST_RESULT:FAIL\n"
            }
        };
        let _ = console_backend_write_all(sentinel);
        #[expect(clippy::empty_loop)]
        loop {}
    }
}

declare_target!(Target);
