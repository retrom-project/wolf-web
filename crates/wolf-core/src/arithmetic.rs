//! IDA-verified WOLF RPG Editor integer arithmetic, Park–Miller RNG, and variable addressing.
//!
//! Ported from MPL-2.0 `wolf-rs` (`0xa0e590`, `942820`, `A0F554..A0F588`, `9E51BE..9E5383`,
//! `9E2260`, `9E53E0`, `BA6B62`).

use crate::render_scene::WOLF_PI;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Lower bound of WOLF integer arithmetic clamping (`-2,000,000,000`).
pub const WOLF_INT_MIN: i32 = -2_000_000_000;
/// Upper bound of WOLF integer arithmetic clamping (`+2,000,000,000`).
pub const WOLF_INT_MAX: i32 = 2_000_000_000;

/// Lower bound when opcode `121` enables the `±999,999` clamp flag.
pub const WOLF_CLAMP_999999_MIN: i32 = -999_999;
/// Upper bound when opcode `121` enables the `±999,999` clamp flag.
pub const WOLF_CLAMP_999999_MAX: i32 = 999_999;

/// Park–Miller LCG multiplier (`942857`).
const PARK_MILLER_MUL: u64 = 16_807;
/// Park–Miller LCG prime modulus (`2^31 - 1`).
const PARK_MILLER_MOD: u64 = 2_147_483_647;
/// Rejection ceiling matching GamePro `942857..9428B4` (`2,000,000,000`).
const PARK_MILLER_REJECT_CEILING: u32 = 2_000_000_000;

/// Errors returned by WOLF arithmetic, RNG, or variable address decoding.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ArithmeticError {
    #[error("native signed division overflow (i32::MIN / -1)")]
    DivisionOverflow,
    #[error("native signed remainder overflow (i32::MIN % -1)")]
    RemainderOverflow,
    #[error("native RNG reached zero state and requires host clock reseed")]
    RngZeroReseedRequired,
    #[error("native atoi integer overflow")]
    AtoiOverflow,
    #[error("variable address {0} requires an active common-event context")]
    MissingCommonContext(i32),
    #[error("common-event variable address overflow")]
    CommonAddressOverflow,
    #[error("unresolved variable address: {0}")]
    InvalidAddress(i32),
    #[error("string variable address {0} cannot be used directly as a numeric target")]
    StringAddressNotNumeric(i32),
    #[error("address {0} is not a string variable address")]
    NotStringAddress(i32),
}

/// Deterministic Park–Miller LCG matching GamePro `942820`.
///
/// Shared by VM arithmetic (`121` random) and actor movement routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WolfRng {
    state: u32,
}

impl WolfRng {
    /// Creates a new generator with the given initial state.
    pub const fn new(seed: u32) -> Self {
        Self { state: seed }
    }

    /// Returns the raw internal RNG state.
    pub const fn state(&self) -> u32 {
        self.state
    }

    /// Replaces the raw internal RNG state (e.g., on save restore or host clock reseed).
    pub fn set_state(&mut self, state: u32) {
        self.state = state;
    }

    /// Advances the generator per `942857..9428B4`, rejecting draws `> 2,000,000,000`.
    ///
    /// If the modular product reaches `0` (for states `0`, `2_147_483_647`, or
    /// `4_294_967_294`), native GamePro falls back to `GetTickCount`; here we return
    /// [`ArithmeticError::RngZeroReseedRequired`] without mutating `self.state`.
    pub fn next_raw(&mut self) -> Result<u32, ArithmeticError> {
        let mut next = self.state;
        loop {
            next = ((u64::from(next) * PARK_MILLER_MUL) % PARK_MILLER_MOD) as u32;
            if next == 0 {
                return Err(ArithmeticError::RngZeroReseedRequired);
            }
            if next <= PARK_MILLER_REJECT_CEILING {
                break;
            }
        }
        self.state = next;
        Ok(next)
    }

    /// Draws an inclusive random integer between `a` and `b` (in either order)
    /// matching `A0F554..A0F588` (32-bit wrapping SUB/ABS/INC, unsigned REM, signed MIN/ADD).
    pub fn random_inclusive(&mut self, a: i32, b: i32) -> Result<i32, ArithmeticError> {
        let next = self.next_raw()?;
        let width = a.wrapping_sub(b).wrapping_abs().wrapping_add(1) as u32;
        Ok(a.min(b).wrapping_add((next % width) as i32))
    }
}

/// Binary arithmetic operations from GamePro opcode `121` (`0xa0e590`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    RandomInclusive,
    BitAnd,
    BitOr,
    BitXor,
    SignedShift,
    /// `atan2(y, x)` in tenths of a degree (`0..3600`).
    Angle,
}

/// Destination update operations from GamePro opcode `121`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UpdateOp {
    Set,
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Min,
    Max,
    Abs,
    /// `sin(n * WOLF_PI / 1800) * 1000` (n in tenths of a degree).
    Sine,
    /// `cos(n * WOLF_PI / 1800) * 1000` (n in tenths of a degree).
    Cosine,
    /// `sqrt(max(0, n)) * 1000`.
    Sqrt,
}

/// Namespace for IDA-verified WOLF integer arithmetic (`0xa0e590`, `0xa10f60`/`0xa10f88`).
pub struct WolfInteger;

impl WolfInteger {
    /// Clamps a 64-bit intermediate integer to WOLF's `±2,000,000,000` bounds.
    #[inline]
    pub fn clamp_2b(n: i64) -> i32 {
        n.clamp(i64::from(WOLF_INT_MIN), i64::from(WOLF_INT_MAX)) as i32
    }

    /// Clamps an integer to WOLF's optional `±999,999` bounds.
    #[inline]
    pub fn clamp_999999(n: i32) -> i32 {
        n.clamp(WOLF_CLAMP_999999_MIN, WOLF_CLAMP_999999_MAX)
    }

    /// Signed shift: positive shifts left, negative shifts arithmetic right, count masked to `& 31`.
    #[inline]
    pub fn signed_shift(a: i32, b: i32) -> i32 {
        let bits = b.unsigned_abs() & 31;
        if b >= 0 {
            a.wrapping_shl(bits)
        } else {
            a >> bits
        }
    }

    /// IDA-verified `atan2` angle in tenths of a degree (`0..3600`).
    #[inline]
    pub fn angle(x: i32, y: i32) -> i32 {
        (3600 - (f64::from(y).atan2(f64::from(x)) / -WOLF_PI * 1800.0) as i32) % 3600
    }

    /// IDA-verified sine: `sin(tenths_deg * WOLF_PI / 1800.0) * 1000.0` truncated to `i32`.
    #[inline]
    pub fn sine(tenths_deg: i32) -> i32 {
        ((f64::from(tenths_deg) * WOLF_PI / 1800.0).sin() * 1000.0) as i32
    }

    /// IDA-verified cosine: `cos(tenths_deg * WOLF_PI / 1800.0) * 1000.0` truncated to `i32`.
    #[inline]
    pub fn cosine(tenths_deg: i32) -> i32 {
        ((f64::from(tenths_deg) * WOLF_PI / 1800.0).cos() * 1000.0) as i32
    }

    /// IDA-verified square root: `sqrt(n.max(0)) * 1000.0` truncated to `i32`.
    #[inline]
    pub fn sqrt(n: i32) -> i32 {
        (f64::from(n.max(0)).sqrt() * 1000.0) as i32
    }

    /// Evaluates a binary WOLF integer operation.
    ///
    /// - `Add`, `Sub`, `Mul` clamp to `±2,000,000,000`.
    /// - `Div` and `Rem` substitute `1` when divisor `b == 0` (no panic/error on div-by-zero).
    /// - `RandomInclusive` consumes one draw from `rng`.
    pub fn compute_binary(
        a: i32,
        b: i32,
        op: BinaryOp,
        rng: &mut WolfRng,
    ) -> Result<i32, ArithmeticError> {
        match op {
            BinaryOp::Add => Ok(Self::clamp_2b(i64::from(a) + i64::from(b))),
            BinaryOp::Sub => Ok(Self::clamp_2b(i64::from(a) - i64::from(b))),
            BinaryOp::Mul => Ok(Self::clamp_2b(i64::from(a) * i64::from(b))),
            BinaryOp::Div => a
                .checked_div(if b == 0 { 1 } else { b })
                .ok_or(ArithmeticError::DivisionOverflow),
            BinaryOp::Rem => a
                .checked_rem(if b == 0 { 1 } else { b })
                .ok_or(ArithmeticError::RemainderOverflow),
            BinaryOp::RandomInclusive => rng.random_inclusive(a, b),
            BinaryOp::BitAnd => Ok(a & b),
            BinaryOp::BitOr => Ok(a | b),
            BinaryOp::BitXor => Ok(a ^ b),
            BinaryOp::SignedShift => Ok(Self::signed_shift(a, b)),
            BinaryOp::Angle => Ok(Self::angle(a, b)),
        }
    }

    /// Applies a WOLF destination update operator to `old` with `operand`,
    /// optionally clamping the final value to `±999,999`.
    pub fn apply_update(
        old: i32,
        operand: i32,
        op: UpdateOp,
        clamp_999999: bool,
    ) -> Result<i32, ArithmeticError> {
        let mut dummy_rng = WolfRng::new(1);
        let value = match op {
            UpdateOp::Set => operand,
            UpdateOp::Add => Self::compute_binary(old, operand, BinaryOp::Add, &mut dummy_rng)?,
            UpdateOp::Sub => Self::compute_binary(old, operand, BinaryOp::Sub, &mut dummy_rng)?,
            UpdateOp::Mul => Self::compute_binary(old, operand, BinaryOp::Mul, &mut dummy_rng)?,
            UpdateOp::Div => Self::compute_binary(old, operand, BinaryOp::Div, &mut dummy_rng)?,
            UpdateOp::Rem => Self::compute_binary(old, operand, BinaryOp::Rem, &mut dummy_rng)?,
            UpdateOp::Min => old.min(operand),
            UpdateOp::Max => old.max(operand),
            UpdateOp::Abs => operand.wrapping_abs(),
            UpdateOp::Sine => Self::sine(operand),
            UpdateOp::Cosine => Self::cosine(operand),
            UpdateOp::Sqrt => Self::sqrt(operand),
        };
        Ok(if clamp_999999 {
            Self::clamp_999999(value)
        } else {
            value
        })
    }

    /// Truncates an `f64` toward zero and clamps to WOLF's standard `±2,000,000,000` range
    /// (`Game.exe` `0x70db20`), saturating non-finite values cleanly.
    #[inline]
    pub fn clamp_2b_f64(v: f64) -> i32 {
        if !v.is_finite() {
            return if v.is_sign_negative() {
                WOLF_INT_MIN
            } else {
                WOLF_INT_MAX
            };
        }
        if v >= f64::from(WOLF_INT_MAX) {
            WOLF_INT_MAX
        } else if v <= f64::from(WOLF_INT_MIN) {
            WOLF_INT_MIN
        } else {
            v.trunc() as i32
        }
    }

    /// Evaluates a binary `op=121` operation in native `実数計算` (`flags & 0x02`) `f64` mode
    /// (`Game.exe` `0x70ed81..0x70eeea`).
    ///
    /// Preserves fractional quotients such as `50 / 100 = 0.5` before the destination update
    /// (`*=`, `/=`, etc.) runs, clamps integer products whose magnitude reaches `2_000_000_000`,
    /// and substitutes `1` when divisor `b == 0`.
    pub fn compute_binary_real(
        a: i32,
        b: i32,
        op: BinaryOp,
        rng: &mut WolfRng,
    ) -> Result<f64, ArithmeticError> {
        match op {
            BinaryOp::Add => Ok(f64::from(a) + f64::from(b)),
            BinaryOp::Sub => Ok(f64::from(a) - f64::from(b)),
            BinaryOp::Mul => {
                let prod = i64::from(a) * i64::from(b);
                if prod.abs() >= i64::from(WOLF_INT_MAX) {
                    Ok(f64::from(Self::clamp_2b(prod)))
                } else {
                    Ok(prod as f64)
                }
            }
            BinaryOp::Div => Ok(f64::from(a) / f64::from(if b == 0 { 1 } else { b })),
            BinaryOp::Rem => Ok(f64::from(
                a.checked_rem(if b == 0 { 1 } else { b })
                    .ok_or(ArithmeticError::RemainderOverflow)?,
            )),
            BinaryOp::RandomInclusive => Ok(f64::from(rng.random_inclusive(a, b)?)),
            BinaryOp::BitAnd => Ok(f64::from(a & b)),
            BinaryOp::BitOr => Ok(f64::from(a | b)),
            BinaryOp::BitXor => Ok(f64::from(a ^ b)),
            BinaryOp::SignedShift => Ok(f64::from(Self::signed_shift(a, b))),
            BinaryOp::Angle => Ok(f64::from(Self::angle(a, b))),
        }
    }

    /// Applies an `op=121` destination update in native `実数計算` (`flags & 0x02`) `f64` mode
    /// (`Game.exe` `0x70eeeb..0x70f16c`), truncating toward zero, clamping to `±2,000,000,000`,
    /// and optionally applying `±999,999` clamp.
    pub fn apply_update_real(
        old: i32,
        operand: f64,
        op: UpdateOp,
        clamp_999999: bool,
    ) -> Result<i32, ArithmeticError> {
        let value = match op {
            UpdateOp::Set => Self::clamp_2b_f64(operand),
            UpdateOp::Add => Self::clamp_2b_f64(f64::from(old) + operand),
            UpdateOp::Sub => Self::clamp_2b_f64(f64::from(old) - operand),
            UpdateOp::Mul => Self::clamp_2b_f64(f64::from(old) * operand),
            UpdateOp::Div => {
                let denom = if operand == 0.0 { 1.0 } else { operand };
                Self::clamp_2b_f64(f64::from(old) / denom)
            }
            UpdateOp::Rem => {
                let d = Self::clamp_2b_f64(operand);
                let d = if d == 0 { 1 } else { d };
                old.checked_rem(d)
                    .ok_or(ArithmeticError::RemainderOverflow)?
            }
            UpdateOp::Max => {
                if operand > f64::from(old) {
                    Self::clamp_2b_f64(operand)
                } else {
                    old
                }
            }
            UpdateOp::Min => {
                if f64::from(old) > operand {
                    Self::clamp_2b_f64(operand)
                } else {
                    old
                }
            }
            UpdateOp::Abs => Self::clamp_2b_f64(operand.abs()),
            UpdateOp::Sine => Self::clamp_2b_f64((operand * WOLF_PI / 1800.0).sin() * 1000.0),
            UpdateOp::Cosine => Self::clamp_2b_f64((operand * WOLF_PI / 1800.0).cos() * 1000.0),
            UpdateOp::Sqrt => Self::clamp_2b_f64(operand.max(0.0).sqrt() * 1000.0),
        };
        Ok(if clamp_999999 {
            Self::clamp_999999(value)
        } else {
            value
        })
    }

    /// Parses a string to `i32` with GamePro `BA6B62` (`atoi`) rules, rejecting overflow.
    pub fn parse_native_integer(source: &str) -> Result<i32, ArithmeticError> {
        let bytes = source
            .trim_start_matches([' ', '\t', '\n', '\r', '\u{b}', '\u{c}'])
            .as_bytes();
        let (negative, mut i) = match bytes.first() {
            Some(b'-') => (true, 1),
            Some(b'+') => (false, 1),
            _ => (false, 0),
        };
        let mut value = 0i64;
        while let Some(c @ b'0'..=b'9') = bytes.get(i) {
            value = value
                .checked_mul(10)
                .and_then(|v| v.checked_add(i64::from(c - b'0')))
                .ok_or(ArithmeticError::AtoiOverflow)?;
            i += 1;
        }
        i32::try_from(if negative { -value } else { value })
            .map_err(|_| ArithmeticError::AtoiOverflow)
    }
}

/// WOLF database bank selector (`9E51BE..9E5383`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum DatabaseKind {
    /// User Database (`1,000,000,000..=1,099,999,999`).
    User,
    /// Changeable / Mutable Database (`1,100,000,000..=1,199,999,999`).
    Mutable,
    /// System Database (`1,300,000,000..=1,399,999,999`).
    System,
}

/// Decoded composite database cell address (`9E51BE..9E5383`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DatabaseAddress {
    pub kind: DatabaseKind,
    pub type_id: usize,
    pub row: usize,
    pub field: usize,
}

impl DatabaseAddress {
    /// Decodes a 10-digit WOLF database operand into `(kind, type_id, row, field)`.
    pub const fn decode(encoded: i32) -> Option<Self> {
        let (kind, base) = match encoded {
            1_000_000_000..=1_099_999_999 => (DatabaseKind::User, 1_000_000_000),
            1_100_000_000..=1_199_999_999 => (DatabaseKind::Mutable, 1_100_000_000),
            1_300_000_000..=1_399_999_999 => (DatabaseKind::System, 1_300_000_000),
            _ => return None,
        };
        Some(Self {
            kind,
            type_id: ((encoded - base) / 1_000_000) as usize,
            row: ((encoded % 1_000_000) / 100) as usize,
            field: (encoded % 100) as usize,
        })
    }

    /// Re-encodes back to WOLF's decimal address representation if within range.
    pub fn encode(&self) -> Option<i32> {
        if self.type_id >= 100 || self.row >= 10_000 || self.field >= 100 {
            return None;
        }
        let base = match self.kind {
            DatabaseKind::User => 1_000_000_000,
            DatabaseKind::Mutable => 1_100_000_000,
            DatabaseKind::System => 1_300_000_000,
        };
        Some(base + (self.type_id as i32) * 1_000_000 + (self.row as i32) * 100 + self.field as i32)
    }
}

/// Decoded WOLF string variable bank (`9E53E0` / `A0D330`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum StringVarAddress {
    /// Global string variable `S[n]` (`3,000,000..=3,999,999`).
    Global(i32),
    /// System string variable `SysS[n]` (`9,900,000..=9,999,999`).
    System(i32),
    /// Persistent common-event self string slot (`5..=9`) inside common event `common_id`.
    Common { common_id: u32, slot: u8 },
    /// Character/event graphic filename (`9_100_000..=9_199_999` slot `9`: `actor_slot = (n - 9_100_000) / 10`;
    /// `8000` = player, `8001..=8005` = party followers, `9000` = current event, `0..8000` = map event).
    ActorGraphic(i32),
}

/// Decoded WOLF variable address across all standard banks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VarAddress {
    /// Normal / Global variable `V[n]` (`2,000,000..=2,999,999`).
    Global(i32),
    /// Current map event self variable `Self[0..=9]` (`1,100,000..=1,199,999`).
    Event(i32),
    /// Absolute map event self variable within the active map (`1,000,000..=1,099,999`).
    MapEvent { event: u32, slot: i32 },
    /// Persistent common-event numeric self variable (`15,000,000..=15,999,999` or contextual `1,600,000..=1,699,999`).
    Common { common_id: u32, slot: u8 },
    /// System numeric variable `Sys[n]` (`9,000,000..=9,099,999`).
    System(i32),
    /// Built-in inline random integer `0..=max` (`8,000,000..=8,999,999`).
    RandomMax(i32),
    /// Character/event live coordinate & attribute bank (`9,100,000..=9,199,999`, `field` in `0..=8`).
    ///
    /// `actor_slot = (encoded - 9_100_000) / 10`: `8000` = player, `8001..=8005` = followers,
    /// `9000` = this event, `0..8000` = map event ID.
    ActorProp { actor_slot: i32, field: u8 },
    /// Database cell reference (`1,0xx..`, `1,1xx..`, `1,3xx..`).
    Database(DatabaseAddress),
    /// String variable reference (`3,000,000..`, `9,900,000..`, common self slots `5..=9`, `9,1xx..9`).
    String(StringVarAddress),
}

/// Decoded WOLF operand: either a literal integer (`< 1,000,000`) or a variable address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Operand {
    Literal(i32),
    Var(VarAddress),
}

fn decode_contextual_common(
    encoded: i32,
    common_event: Option<u32>,
) -> Result<(u32, u8), ArithmeticError> {
    let common_id = common_event.ok_or(ArithmeticError::MissingCommonContext(encoded))?;
    let slot = (encoded % 100) as u8;
    common_id
        .checked_mul(100)
        .and_then(|base| base.checked_add(u32::from(slot)))
        .filter(|&flat| flat < 1_000_000)
        .ok_or(ArithmeticError::CommonAddressOverflow)?;
    Ok((common_id, slot))
}

/// Decodes a WOLF string variable address (`9E53E0`), using `common_event` for `1,600,005..=1,600,009`.
pub fn decode_string_address(
    encoded: i32,
    common_event: Option<u32>,
) -> Result<StringVarAddress, ArithmeticError> {
    match encoded {
        1_600_000..=1_699_999 if (5..=9).contains(&(encoded % 100)) => {
            let (common_id, slot) = decode_contextual_common(encoded, common_event)?;
            Ok(StringVarAddress::Common { common_id, slot })
        }
        15_000_000..=15_999_999 if (5..=9).contains(&(encoded % 100)) => {
            let offset = (encoded - 15_000_000) as u32;
            Ok(StringVarAddress::Common {
                common_id: offset / 100,
                slot: (offset % 100) as u8,
            })
        }
        3_000_000..=3_999_999 => Ok(StringVarAddress::Global(encoded - 3_000_000)),
        9_100_000..=9_199_999 if encoded % 10 == 9 => {
            Ok(StringVarAddress::ActorGraphic((encoded - 9_100_000) / 10))
        }
        9_900_000..=9_999_999 => Ok(StringVarAddress::System(encoded - 9_900_000)),
        _ => Err(ArithmeticError::NotStringAddress(encoded)),
    }
}

/// Decodes any WOLF variable address (`>= 1,000,000`) across `Global`, `Event`, `MapEvent`,
/// `Common`, `System`, `RandomMax`, `ActorProp`, `Database`, and `String` banks.
pub fn decode_address(
    encoded: i32,
    common_event: Option<u32>,
) -> Result<VarAddress, ArithmeticError> {
    if let Some(db) = DatabaseAddress::decode(encoded) {
        return Ok(VarAddress::Database(db));
    }
    if let Ok(string_addr) = decode_string_address(encoded, common_event) {
        return Ok(VarAddress::String(string_addr));
    }
    match encoded {
        1_000_000..=1_099_999 => Ok(VarAddress::MapEvent {
            event: ((encoded - 1_000_000) / 10) as u32,
            slot: encoded % 10,
        }),
        1_100_000..=1_199_999 => Ok(VarAddress::Event(encoded % 10)),
        1_600_000..=1_699_999 => {
            let (common_id, slot) = decode_contextual_common(encoded, common_event)?;
            Ok(VarAddress::Common { common_id, slot })
        }
        2_000_000..=2_999_999 => Ok(VarAddress::Global(encoded - 2_000_000)),
        8_000_000..=8_999_999 => Ok(VarAddress::RandomMax(encoded - 8_000_000)),
        9_000_000..=9_099_999 => Ok(VarAddress::System(encoded - 9_000_000)),
        9_100_000..=9_199_999 => Ok(VarAddress::ActorProp {
            actor_slot: (encoded - 9_100_000) / 10,
            field: (encoded % 10) as u8,
        }),
        15_000_000..=15_999_999 => {
            let offset = (encoded - 15_000_000) as u32;
            Ok(VarAddress::Common {
                common_id: offset / 100,
                slot: (offset % 100) as u8,
            })
        }
        _ => Err(ArithmeticError::InvalidAddress(encoded)),
    }
}

/// Decodes a numeric destination variable address, rejecting string variable banks.
pub fn decode_numeric_address(
    encoded: i32,
    common_event: Option<u32>,
) -> Result<VarAddress, ArithmeticError> {
    match decode_address(encoded, common_event)? {
        VarAddress::String(_) => Err(ArithmeticError::StringAddressNotNumeric(encoded)),
        other => Ok(other),
    }
}

/// Returns `true` when `encoded` lies in an unmapped WOLF 3.72 numeric address gap where native
/// `Game.exe` (`sub_9CB460` / `sub_9C8A90`) silently returns `0` on read and silently no-ops on
/// write: `[4_000_000..8_000_000)` and `[9_200_000..1_000_000_000)` excluding `9_900_000..=9_999_999`
/// (`SysS`) and `15_000_000..=15_999_999` (absolute common self).
///
/// Crucially, `16_000_000..=16_999_999` (authoring typo in debug scripts such as `01_Kalwud_no_Tori`)
/// is an unmapped gap and must **not** be aliased to `15_000_000..=15_999_999`.
pub const fn is_unmapped_numeric_address(encoded: i32) -> bool {
    (encoded >= 4_000_000 && encoded < 8_000_000)
        || (encoded >= 9_200_000
            && encoded < 1_000_000_000
            && !(encoded >= 9_900_000 && encoded <= 9_999_999)
            && !(encoded >= 15_000_000 && encoded <= 15_999_999))
}

/// Decodes a raw WOLF operand (`< 1,000,000` is a literal integer; `>= 1,000,000` is a variable address).
pub fn decode_operand(encoded: i32, common_event: Option<u32>) -> Result<Operand, ArithmeticError> {
    if encoded < 1_000_000 {
        Ok(Operand::Literal(encoded))
    } else {
        decode_address(encoded, common_event).map(Operand::Var)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn park_miller_rng_matches_ida_verified_vectors() {
        for (seed, a, b, expected, next_state) in [
            (1, 1, 3, 2, 16_807),
            (1, 600, 400, 524, 16_807),
            (1, -200, -500, -248, 16_807),
            (1, 0, 0, 0, 16_807),
            (120_000, -30, 30, 0, 1_147_995_752),
            (u32::MAX, -100, 100, 24, 16_807),
            (1, i32::MIN, i32::MAX, -2_147_483_647, 16_807),
            (1, 0, i32::MIN, -2_147_466_841, 16_807),
        ] {
            let mut rng = WolfRng::new(seed);
            let value = rng.random_inclusive(a, b).unwrap();
            assert_eq!(value, expected, "seed={seed} range={a}..={b}");
            assert_eq!(rng.state(), next_state, "seed={seed}");
        }

        // Sequence vector from wolf-rs native_rng.rs (12 draws of 0..=999_999 from seed 1)
        let mut rng = WolfRng::new(1);
        let mut draws = Vec::new();
        for _ in 0..12 {
            draws.push(rng.random_inclusive(0, 999_999).unwrap());
        }
        assert_eq!(rng.state(), 1_784_484_492);
        assert_eq!(draws[9], 564_440);
    }

    #[test]
    fn rng_zero_reseed_boundaries_fail_without_mutating_state() {
        for seed in [0, 2_147_483_647, 4_294_967_294] {
            let mut rng = WolfRng::new(seed);
            assert_eq!(
                rng.random_inclusive(1, 3),
                Err(ArithmeticError::RngZeroReseedRequired)
            );
            assert_eq!(rng.state(), seed);
        }
    }

    #[test]
    fn wolf_integer_clamping_div_zero_and_math_functions() {
        let mut rng = WolfRng::new(1);
        // ±2,000,000,000 clamp on add/sub/mul
        assert_eq!(
            WolfInteger::compute_binary(1_500_000_000, 1_500_000_000, BinaryOp::Add, &mut rng)
                .unwrap(),
            WOLF_INT_MAX
        );
        assert_eq!(
            WolfInteger::compute_binary(-1_500_000_000, 1_500_000_000, BinaryOp::Sub, &mut rng)
                .unwrap(),
            WOLF_INT_MIN
        );
        assert_eq!(
            WolfInteger::compute_binary(100_000, 100_000, BinaryOp::Mul, &mut rng).unwrap(),
            WOLF_INT_MAX
        );
        assert_eq!(
            WolfInteger::compute_binary(-100_000, 100_000, BinaryOp::Mul, &mut rng).unwrap(),
            WOLF_INT_MIN
        );

        // Division / remainder by zero substitutes 1
        assert_eq!(
            WolfInteger::compute_binary(42, 0, BinaryOp::Div, &mut rng).unwrap(),
            42
        );
        assert_eq!(
            WolfInteger::compute_binary(42, 0, BinaryOp::Rem, &mut rng).unwrap(),
            0
        );
        assert_eq!(
            WolfInteger::compute_binary(i32::MIN, -1, BinaryOp::Div, &mut rng),
            Err(ArithmeticError::DivisionOverflow)
        );
        assert_eq!(
            WolfInteger::compute_binary(i32::MIN, -1, BinaryOp::Rem, &mut rng),
            Err(ArithmeticError::RemainderOverflow)
        );

        // ±999,999 clamp on update
        assert_eq!(
            WolfInteger::apply_update(999_998, 5, UpdateOp::Add, true).unwrap(),
            999_999
        );
        assert_eq!(
            WolfInteger::apply_update(-999_998, 5, UpdateOp::Sub, true).unwrap(),
            -999_999
        );

        // Signed shift
        assert_eq!(WolfInteger::signed_shift(1, 4), 16);
        assert_eq!(WolfInteger::signed_shift(-16, -2), -4);

        // Trig & sqrt (GamePro constants)
        assert_eq!(WolfInteger::sine(0), 0);
        assert_eq!(WolfInteger::sine(900), 1000);
        assert_eq!(WolfInteger::cosine(0), 1000);
        assert_eq!(WolfInteger::cosine(1800), -1000);
        assert_eq!(WolfInteger::sqrt(4), 2000);
        assert_eq!(WolfInteger::sqrt(-9), 0);

        // Angle (tenths of a degree)
        assert_eq!(WolfInteger::angle(1, 0), 0);
        assert_eq!(WolfInteger::angle(0, 1), 900);
        assert_eq!(WolfInteger::angle(-1, 0), 1800);
        assert_eq!(WolfInteger::angle(0, -1), 2700);
    }

    #[test]
    fn variable_address_decoding_covers_all_wolf_banks() {
        assert_eq!(
            decode_address(2_000_042, None).unwrap(),
            VarAddress::Global(42)
        );
        assert_eq!(
            decode_address(1_100_007, None).unwrap(),
            VarAddress::Event(7)
        );
        assert_eq!(
            decode_address(1_000_123, None).unwrap(),
            VarAddress::MapEvent { event: 12, slot: 3 }
        );
        assert_eq!(
            decode_address(9_000_033, None).unwrap(),
            VarAddress::System(33)
        );
        assert_eq!(
            decode_address(15_002_315, None).unwrap(),
            VarAddress::Common {
                common_id: 23,
                slot: 15
            }
        );
        assert_eq!(
            decode_address(1_600_015, Some(23)).unwrap(),
            VarAddress::Common {
                common_id: 23,
                slot: 15
            }
        );
        assert_eq!(
            decode_address(1_600_015, None),
            Err(ArithmeticError::MissingCommonContext(1_600_015))
        );

        // String banks
        assert_eq!(
            decode_address(3_000_005, None).unwrap(),
            VarAddress::String(StringVarAddress::Global(5))
        );
        assert_eq!(
            decode_address(9_900_080, None).unwrap(),
            VarAddress::String(StringVarAddress::System(80))
        );
        assert_eq!(
            decode_address(15_001_705, None).unwrap(),
            VarAddress::String(StringVarAddress::Common {
                common_id: 17,
                slot: 5
            })
        );
        assert_eq!(
            decode_address(1_600_005, Some(17)).unwrap(),
            VarAddress::String(StringVarAddress::Common {
                common_id: 17,
                slot: 5
            })
        );
        assert!(decode_numeric_address(3_000_005, None).is_err());

        // Database banks
        let db_mutable = DatabaseAddress::decode(1_109_000_700).unwrap();
        assert_eq!(
            db_mutable,
            DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 9,
                row: 7,
                field: 0,
            }
        );
        assert_eq!(db_mutable.encode(), Some(1_109_000_700));
        assert_eq!(
            decode_address(1_311_000_200, None).unwrap(),
            VarAddress::Database(DatabaseAddress {
                kind: DatabaseKind::System,
                type_id: 11,
                row: 2,
                field: 0,
            })
        );
        assert_eq!(
            DatabaseAddress::decode(1_007_123_456).unwrap().kind,
            DatabaseKind::User
        );
        assert!(DatabaseAddress::decode(1_200_000_000).is_none());

        // Literals vs variables
        assert_eq!(decode_operand(-500, None).unwrap(), Operand::Literal(-500));
        assert_eq!(
            decode_operand(999_999, None).unwrap(),
            Operand::Literal(999_999)
        );
        assert_eq!(
            decode_operand(2_000_000, None).unwrap(),
            Operand::Var(VarAddress::Global(0))
        );
    }

    #[test]
    fn parse_native_integer_matches_atoi_with_overflow_checks() {
        assert_eq!(WolfInteger::parse_native_integer("  -42abc").unwrap(), -42);
        assert_eq!(WolfInteger::parse_native_integer("+123").unwrap(), 123);
        assert_eq!(WolfInteger::parse_native_integer("no digits").unwrap(), 0);
        assert_eq!(
            WolfInteger::parse_native_integer("99999999999999"),
            Err(ArithmeticError::AtoiOverflow)
        );
    }

    #[test]
    fn unmapped_numeric_address_matches_wolf372_gaps_without_aliasing_16m() {
        // Valid mapped banks are never classified as unmapped.
        assert!(!is_unmapped_numeric_address(999_999));
        assert!(!is_unmapped_numeric_address(2_000_000));
        assert!(!is_unmapped_numeric_address(3_999_999));
        assert!(!is_unmapped_numeric_address(8_000_000));
        assert!(!is_unmapped_numeric_address(9_199_999));
        assert!(!is_unmapped_numeric_address(9_900_000));
        assert!(!is_unmapped_numeric_address(9_999_999));
        assert!(!is_unmapped_numeric_address(15_000_000));
        assert!(!is_unmapped_numeric_address(15_999_999));
        assert!(!is_unmapped_numeric_address(1_000_000_000));

        // Unmapped gaps matching native `Game.exe` `sub_9CB460` / `sub_9C8A90`:
        assert!(is_unmapped_numeric_address(4_000_000));
        assert!(is_unmapped_numeric_address(7_999_999));
        assert!(is_unmapped_numeric_address(9_200_000));
        assert!(is_unmapped_numeric_address(9_899_999));
        assert!(is_unmapped_numeric_address(10_000_000));
        assert!(is_unmapped_numeric_address(14_999_999));
        assert!(is_unmapped_numeric_address(16_000_000));
        assert!(is_unmapped_numeric_address(16_045_110));
        assert!(is_unmapped_numeric_address(999_999_999));

        // Strict decode still fails with InvalidAddress (never aliases 16_xxx_xxx -> 15_xxx_xxx).
        assert_eq!(
            decode_address(16_045_110, None),
            Err(ArithmeticError::InvalidAddress(16_045_110))
        );
    }
}
