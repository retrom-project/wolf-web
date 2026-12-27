//! Pure WOLF world state: database banks, variable/string banks, native `250` & `122`
//! operations, and full variable text expansion (`\v[]`, `\s[]`, `\cself[]`, `\self[]`,
//! `\sys[]`, `\sysS[]`, `\udb[]`, `\cdb[]`, `\sdb[]`).
//!
//! Ported from MPL-2.0 `wolf-rs` (`native_values.rs`, `native_commands.rs`, `runtime.rs`:
//! `945830`, `946A54`, `946C00`, `947C80`, `94FC50`, `9E2260`, `9E8230`, `A058D0`, `A0C450`).
//! Contains zero OS filesystem calls; virtual file operations (`122` modes `0x500`/`0x600`/`0x40200`)
//! route exclusively through [`crate::host::SaveStore`].

mod database;
mod database_mutate;
mod database_table;
mod db_bulk;
mod db_commands;
mod expansion;
mod pathfind;
mod queries_image;
mod queries_map;
mod queries_pathfind;
mod queries_special;
mod regex;
mod regex_parse;
mod slice_hook;
mod string_ops;
mod text_utils;
mod vars;
mod xy_array;

pub use database::DatabaseBank;
pub(crate) use database_mutate::is_db_oob_error as is_db_compat_degradable_error;
pub(crate) use expansion::find_matching_closing_bracket;
pub(crate) use regex::wolf_regex_matches;
#[cfg(test)]
pub(crate) use regex::wolf_regex_search;
pub(crate) use text_utils::wolf_find_substring;
pub(crate) use vars::resolve_actor_slot;

use crate::arithmetic::{
    ArithmeticError, DatabaseAddress, DatabaseKind, StringVarAddress, WolfRng,
};
#[cfg(test)]
use crate::arithmetic::{VarAddress, decode_string_address};
#[cfg(test)]
use crate::host::{AssetHost, SaveStore};
use crate::host::{Diagnostic, ExecutionMode, HostError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use thiserror::Error;
use vars::check_string_limit;
#[cfg(test)]
use wolf_data::{Database, DatabaseProject, DatabaseType, RawCommand};

/// Maximum single string byte length (`16 MiB`, matching `wolf-rs` budget).
pub const MAX_STRING_BYTES: usize = 16 * 1024 * 1024;
/// Maximum text-expansion passes matching GamePro `94FC50`.
const MAX_EXPANSION_PASSES: usize = 100;
/// Maximum mutable database rows allocated on write/reset.
const MAX_MUTABLE_ROWS: usize = 10_000;
/// Maximum total cells (`rows * fields`) allocated in a single mutable database type.
const MAX_MUTABLE_CELLS: usize = 1_000_000;
/// Maximum total cells allocated across all dynamic 2D XY arrays (`op=255`).
const MAX_XY_ARRAY_CELLS: usize = 4_194_304;

/// Errors returned by [`WorldState`] and [`DatabaseBank`] operations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum WorldError {
    #[error("address or arithmetic error: {0}")]
    Arithmetic(#[from] ArithmeticError),
    #[error("database bank {0:?} is not loaded")]
    MissingBank(DatabaseKind),
    #[error("database type {type_id} out of bounds in {kind:?}")]
    MissingType { kind: DatabaseKind, type_id: usize },
    #[error("database cell out of bounds: {0:?}")]
    MissingCell(DatabaseAddress),
    #[error("database field {field} is unused or out of bounds in {kind:?} type {type_id}")]
    InvalidField {
        kind: DatabaseKind,
        type_id: usize,
        field: usize,
    },
    #[error("database write rejected on read-only bank {0:?}")]
    ReadOnlyBank(DatabaseKind),
    #[error("database assignment type mismatch at {0:?}")]
    DatabaseTypeMismatch(DatabaseAddress),
    #[error("database name lookup failed: {0}")]
    DatabaseNameLookup(String),
    #[error("database allocation limit exceeded: {0}")]
    DatabaseLimit(String),
    #[error("unsupported or invalid opcode {opcode} parameters: {reason}")]
    InvalidCommand { opcode: u32, reason: String },
    #[error("string byte limit exceeded ({limit} bytes)")]
    StringLimit { limit: usize },
    #[error("variable expansion error: {0}")]
    Expansion(String),
    #[error("missing active map event context for self variable slot {0}")]
    MissingEventContext(i32),
    #[error("system variable {0} write is restricted in strict mode")]
    RestrictedSystemWrite(i32),
    #[error("protected game file write rejected: {0}")]
    ProtectedPath(String),
    #[error("save store unavailable for virtual file operation: {0}")]
    MissingSaveStore(String),
    #[error("host error: {0}")]
    Host(#[from] HostError),
}

/// Typed value stored in a WOLF database cell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DatabaseValue {
    Number(i32),
    Text(String),
}

impl DatabaseValue {
    /// Formats a database value as text for string operations and `\udb`/`\cdb`/`\sdb` expansion.
    pub fn into_text(self) -> String {
        match self {
            Self::Number(n) => n.to_string(),
            Self::Text(s) => s,
        }
    }
}

/// Sparse numeric and string variable storage bank.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Slots {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub numbers: BTreeMap<i32, i32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub strings: BTreeMap<i32, String>,
}

impl Slots {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.numbers.is_empty() && self.strings.is_empty()
    }

    pub fn number(&self, key: i32) -> i32 {
        self.numbers.get(&key).copied().unwrap_or(0)
    }

    pub fn set_number(&mut self, key: i32, value: i32) {
        self.numbers.insert(key, value);
    }

    pub fn string(&self, key: i32) -> &str {
        self.strings.get(&key).map_or("", String::as_str)
    }

    pub fn set_string(&mut self, key: i32, value: String) -> Result<(), WorldError> {
        check_string_limit(&value)?;
        self.strings.insert(key, value);
        Ok(())
    }
}

/// Execution context for resolving relative variable addresses (`Self[n]`, `cself[n]`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VarContext {
    /// Current map ID (used to persist/scope map-event variables).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub map_id: Option<u32>,
    /// Current map event ID (resolves `1,100,000..=1,199,999` `Self[0..=9]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<u32>,
    /// Active common event ID (resolves `1,600,000..=1,699,999` `cself[0..=99]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub common_event: Option<u32>,
}

pub(super) fn is_default_val<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

fn is_true_val<T: Copy + Into<bool>>(v: &T) -> bool {
    (*v).into()
}

fn is_default_text_spacing_scale<T: PartialEq<i32>>(v: &T) -> bool {
    *v == default_text_spacing_scale()
}

fn is_default_game_language_id<T: PartialEq<i32>>(v: &T) -> bool {
    *v == default_game_language_id()
}

mod map_events_serde {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::Slots;

    pub fn serialize<S>(map: &BTreeMap<(u32, u32), Slots>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let entries: Vec<((u32, u32), &Slots)> = map.iter().map(|(&k, v)| (k, v)).collect();
        entries.serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<BTreeMap<(u32, u32), Slots>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let entries = Vec::<((u32, u32), Slots)>::deserialize(deserializer)?;
        Ok(entries.into_iter().collect())
    }
}

/// Compact location of the currently executing VM instruction for `SysS[55]` (`[読]Ev実行経路`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecLocation {
    MapPage {
        map_id: u32,
        event_id: u32,
        page_index: usize,
        pc: usize,
    },
    Common {
        common_id: u32,
        pc: usize,
    },
    Named {
        name: String,
        pc: usize,
    },
}

impl ExecLocation {
    /// Formats `SysS[55]` (`[読]Ev実行経路`) matching Browser Woditor / native WOLF
    /// (`Map0 Ev0 P1 line27`, `CEv12 line5`).
    pub fn format_sys_s55(&self) -> String {
        match self {
            Self::MapPage {
                map_id,
                event_id,
                page_index,
                pc,
            } => format!(
                "Map{map_id} Ev{event_id} P{} line{}",
                page_index + 1,
                pc + 1
            ),
            Self::Common { common_id, pc } => format!("CEv{common_id} line{}", pc + 1),
            Self::Named { name, pc } => format!("{name} line{}", pc + 1),
        }
    }
}

/// Complete mutable runtime state of a WOLF RPG Editor game session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorldState {
    pub databases: DatabaseBank,
    /// Global variables (`V[n]` / `S[n]`).
    #[serde(default, skip_serializing_if = "Slots::is_empty")]
    pub globals: Slots,
    /// Persistent common-event self variables keyed by `common_id * 100 + slot`.
    #[serde(default, skip_serializing_if = "Slots::is_empty")]
    pub commons: Slots,
    /// Active map's event self variables keyed by `event_id` (slots `0..=9`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub events: BTreeMap<u32, Slots>,
    /// Persisted event self variables across visited maps keyed by `(map_id, event_id)`.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        with = "map_events_serde"
    )]
    pub map_events: BTreeMap<(u32, u32), Slots>,
    /// System numeric (`Sys[n]`) and string (`SysS[n]`) variables.
    #[serde(default, skip_serializing_if = "Slots::is_empty")]
    pub systems: Slots,
    /// Deterministic Park–Miller RNG (`942820`).
    pub rng: WolfRng,
    /// Strict vs Compat enforcement policy.
    pub execution_mode: ExecutionMode,
    /// Currently loaded map ID (if any).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_map_id: Option<u32>,
    /// Live character/event numeric properties (`[x, y, x2, y2, height, shadow_graphic, dir, offset_x, offset_y]`,
    /// per GamePro `0x9d034b..0x9d0649`) synced from [`crate::scene::MapScene`] for `9_100_000..=9_199_999`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub actor_props: BTreeMap<i32, [i32; 9]>,
    /// Live character/event graphic filenames synced from [`crate::scene::MapScene`] for `9_1xx_xx9` reads.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub actor_graphics: BTreeMap<i32, String>,
    /// Live map-event display names synced from [`crate::scene::MapScene`] for `122 <<GET_MAPEVENT_NAME_FROM_ID>>`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub actor_names: BTreeMap<u32, String>,
    /// Common-event display names populated from `CommonEvent.dat` for `122 <<GET_COMMONEVENT_ID_FROM_NAME>>`
    /// and `<<GET_COMMONEVENT_NAME_FROM_ID>>`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub common_event_names: BTreeMap<u32, String>,
    /// Default text line spacing from `Game.dat` `configuration[11]` (signed byte).
    #[serde(default, skip_serializing_if = "is_default_val")]
    pub default_line_spacing: i32,
    /// Line spacing scale from `Game.dat` `configuration[35]` (`32`, `0`, or `tile_px.min(32)`).
    #[serde(
        default = "default_text_spacing_scale",
        skip_serializing_if = "is_default_text_spacing_scale"
    )]
    pub spacing_scale: i32,
    /// Default horizontal character spacing squeeze from `Game.dat` `configuration[10]` (signed byte).
    #[serde(default, skip_serializing_if = "is_default_val")]
    pub default_char_spacing_squeeze: i32,
    /// Boot-loaded inline icon table parsed from `BasicData/EncodedIconList.*` (`\i[id] -> path`).
    #[serde(skip)]
    pub icon_table: BTreeMap<u32, String>,
    /// Dynamic 2D numeric XY arrays keyed by integer ID (`op=255`, GamePro `0x14ed230`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub xy_arrays_num: BTreeMap<i32, BTreeMap<u32, BTreeMap<u32, i32>>>,
    /// Dynamic 2D numeric XY arrays keyed by string name (`op=255`, GamePro `0x14ed250`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub xy_arrays_str: BTreeMap<String, BTreeMap<u32, BTreeMap<u32, i32>>>,
    /// Virtual directories created via WOLF Pro `op=1000 sub=1` (`mkdir`) or screenshot/copy
    /// parent auto-creation, stored as normalized lowercase slash-separated paths.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub virtual_dirs: BTreeSet<String>,
    /// Transient dirty mask set on script writes to `Sys[95..=98]` (bits `0..=3`), consumed by
    /// [`crate::audio::AudioController::sync_master_volumes`] and cleared by `sync_to_world`.
    #[serde(skip)]
    pub(crate) dirty_audio_sys_vars: u8,
    /// Transient dirty mask set on script writes to `Sys[104..=105]` (bit `0` = camera X,
    /// bit `1` = camera Y), consumed immediately by [`crate::scene::MapScene::apply_pending_world_writes`].
    #[serde(skip)]
    pub(crate) dirty_camera_sys_vars: u8,
    /// Transient queue of `9_100_000..=9_199_999` field-9 (`StringVarAddress::ActorGraphic`)
    /// writes `(actor_id, graphic)` awaiting immediate application onto [`crate::scene::MapScene`].
    #[serde(skip)]
    pub(crate) pending_actor_graphic_writes: Vec<(i32, String)>,
    /// Effective WOLF behavior-adjustment version (`動作バージョン調整`, `Game.dat` `word[15]`
    /// when `100..10_000` else `word[18]`; `None` falls back to `Sys[115]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behavior_version: Option<i16>,
    /// Deterministic base clock seconds since `2026-01-01 00:00:00 UTC` (`tick_count / 60`),
    /// combined with `Sys[75]` / `Sys[83]` offset to populate `Sys[77..=82]`.
    #[serde(default, skip_serializing_if = "is_default_val")]
    pub clock_base_secs: i64,
    /// Optional local timezone offset in seconds applied to `Sys[77..=82]` when `Sys[75] == 0`
    /// (local time); ignored when `Sys[75] != 0` (UTC/GMT mode). Defaults to `0` (deterministic UTC).
    #[serde(default, skip_serializing_if = "is_default_val")]
    pub local_tz_offset_secs: i32,
    /// Optional host wall-clock Unix UTC timestamp (seconds since `1970-01-01 00:00:00 UTC`).
    /// When `Some`, `sync_deterministic_clock` derives `Sys[77..=82]` from real host time;
    /// when `None` (CLI / headless / unit tests), `Sys[77..=82]` stays strictly deterministic.
    #[serde(skip)]
    pub wall_clock_utc_secs: Option<i64>,
    /// Whether `Game.dat configuration[35] == 1` (WOLF 3.x modern UI/coordinate layout mode,
    /// `GamePro.exe` `0x95bee0` / `0x95c022`).
    #[serde(default, skip_serializing_if = "is_default_val")]
    pub modern_ui_layout: bool,
    /// Game Language ID derived from `Game.dat configuration[17]` (`op=124 0x3000 sel 24`,
    /// `0x9FDBB9`: `[1, 1, 6, 5, 4, 2, 3]`, default `1` = JP).
    #[serde(
        default = "default_game_language_id",
        skip_serializing_if = "is_default_game_language_id"
    )]
    pub game_language_id: i32,
    /// Whether this title uses UTF-8 (`GameConfig::is_utf8`; `false` for legacy CP932 WOLF 2.x).
    #[serde(default = "default_true_world", skip_serializing_if = "is_true_val")]
    pub is_utf8: bool,
    /// Effective project text encoding (`Utf8`, `Cp932`, `Gbk`, `Big5`, `Cp1252`, or `Auto`)
    /// resolved from `BasicData/Game.dat` and `CommonEvent.dat` so native `.sav` readers decode
    /// localized narrative strings with the title's true encoding while preserving raw asset bytes.
    #[serde(skip)]
    pub text_encoding: wolf_data::TextEncoding,
    /// Whether `Game.dat configuration[37] >= 1` enables automatic string↔int coercion in `op=250`.
    #[serde(default, skip_serializing_if = "is_default_val")]
    pub db_250_type_coercion: bool,
    /// Whether `Game.dat configuration[40] == 1` maps Numpad diagonal keys (`1/3/7/9`) to 2-axis input.
    #[serde(default, skip_serializing_if = "is_default_val")]
    pub numpad_diagonal_enabled: bool,
    /// Whether built-in UI/gamepad button labels use ASCII `"Button 1..20"` (non-Japanese games /
    /// locales matching native `Game.exe` `0x7c23d8`) instead of Japanese `"ボタン1..20"`.
    #[serde(default, skip_serializing_if = "is_default_val")]
    pub ascii_ui_labels: bool,
    /// String variables written while `Sys[150] == 1` (escape expansion disabled) that must be
    /// retroactively expanded on next read/write after `Sys[150]` returns to `0` (`sub_42BDA0`).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub dirty_unexpanded_strings: BTreeSet<StringVarAddress>,
    /// Transient script-written mouse coordinates (`Sys[71]`/`Sys[72]`), cleared whenever the host
    /// reports a changed pointer coordinate.
    #[serde(skip)]
    pub(crate) script_mouse_override: Option<[Option<i32>; 2]>,
    /// Transient deduplicated compat diagnostics emitted during world reads/writes and drained by `Vm::tick`.
    #[serde(skip)]
    pub(crate) pending_compat_diagnostics: Vec<Diagnostic>,
    /// Transient bounded LRU cache of decoded RGBA images for 60Hz `op=122` `GET_IMAGE_ARGB` /
    /// `LOAD_IMAGE_TO_XY` queries; invalidated when `SAVE_PNG_FROM_XY` writes a file.
    #[serde(skip)]
    pub(super) image_rgba_cache: VecDeque<(String, Arc<DecodedRgbaImage>)>,
    /// Transient active VM instruction location for on-demand `SysS[55]` (`[読]Ev実行経路`) reads.
    #[serde(skip)]
    pub(crate) current_exec_location: Option<ExecLocation>,
    /// Optional read-only `RTXTTHK1` display-boundary translation hook (never serialized in saves).
    #[serde(skip)]
    pub text_hook: Option<Arc<crate::text_hook::TextHook>>,
    /// Transient string variables currently being consumed iteratively by `op=122` `0x300`/`0x400`
    /// so remaining suffixes after iteration 1 are never re-matched by pre-slice translation.
    #[serde(skip)]
    pub(crate) active_slice_vars: BTreeSet<StringVarAddress>,
    /// Transient string variables holding display text already translated by a pre-slice
    /// `op=122` `0x300`/`0x400` hook, preventing double translation across chained boundaries.
    #[serde(skip)]
    pub(crate) translated_string_vars: BTreeSet<StringVarAddress>,
}

const fn default_text_spacing_scale() -> i32 {
    32
}

const fn default_game_language_id() -> i32 {
    1
}

const fn default_true_world() -> bool {
    true
}

impl Default for WorldState {
    fn default() -> Self {
        let mut systems = Slots::new();
        // Default download status idle (`Sys[48] = 1`; `0` = in progress, `-1` = failed),
        // OS mouse pointer visible (`Sys[74] = 1`), WOLF audio master volumes (`100%`),
        // and WOLF 3.72 native boot telemetry/control defaults (`sub_948750` / `sub_949380`).
        systems.set_number(42, 1);
        systems.set_number(48, 1);
        systems.set_number(74, 1);
        systems.set_number(85, 0);
        systems.set_number(100, 100);
        systems.set_number(101, 100);
        systems.set_number(102, 100);
        systems.set_number(113, 0);
        systems.set_number(134, 1);
        systems.set_number(135, 1);
        systems.set_number(136, 0);
        systems.set_number(140, 0);
        systems.set_number(143, 0);
        systems.set_number(146, 1);
        systems.set_number(150, 0);
        systems.set_number(163, 1);
        Self {
            databases: DatabaseBank::new(),
            globals: Slots::new(),
            commons: Slots::new(),
            events: BTreeMap::new(),
            map_events: BTreeMap::new(),
            systems,
            rng: WolfRng::new(1),
            execution_mode: ExecutionMode::Strict,
            active_map_id: None,
            actor_props: BTreeMap::new(),
            actor_graphics: BTreeMap::new(),
            actor_names: BTreeMap::new(),
            common_event_names: BTreeMap::new(),
            default_line_spacing: 0,
            spacing_scale: 32,
            default_char_spacing_squeeze: 0,
            icon_table: BTreeMap::new(),
            xy_arrays_num: BTreeMap::new(),
            xy_arrays_str: BTreeMap::new(),
            virtual_dirs: BTreeSet::new(),
            dirty_audio_sys_vars: 0,
            dirty_camera_sys_vars: 0,
            pending_actor_graphic_writes: Vec::new(),
            behavior_version: None,
            clock_base_secs: 0,
            local_tz_offset_secs: 0,
            wall_clock_utc_secs: None,
            modern_ui_layout: false,
            game_language_id: 1,
            is_utf8: true,
            text_encoding: wolf_data::TextEncoding::Auto,
            db_250_type_coercion: false,
            numpad_diagonal_enabled: false,
            ascii_ui_labels: false,
            dirty_unexpanded_strings: BTreeSet::new(),
            script_mouse_override: None,
            pending_compat_diagnostics: Vec::new(),
            image_rgba_cache: VecDeque::new(),
            current_exec_location: None,
            text_hook: None,
            active_slice_vars: BTreeSet::new(),
            translated_string_vars: BTreeSet::new(),
        }
    }
}

impl WorldState {
    /// Returns the effective text encoding for decoding localized binary strings (e.g. native `.sav`).
    pub const fn effective_text_encoding(&self) -> wolf_data::TextEncoding {
        match self.text_encoding {
            wolf_data::TextEncoding::Auto => {
                if self.is_utf8 {
                    wolf_data::TextEncoding::Utf8
                } else {
                    wolf_data::TextEncoding::Auto
                }
            }
            explicit => explicit,
        }
    }

    /// Returns all 5 WOLF 3.x runtime custom font-family overrides (`SysS[62..=65]` + `SysS[67]`
    /// for `\font[0]`..`\font[4]`), yielding `None` for empty/whitespace-only slots.
    pub fn font_slot_overrides_all(&self) -> [Option<&str>; 5] {
        const SLOTS: [i32; 5] = [62, 63, 64, 65, 67];
        std::array::from_fn(|idx| {
            let name = self.systems.string(SLOTS[idx]).trim();
            (!name.is_empty()).then_some(name)
        })
    }
}

/// Outcome returned by [`WorldState::execute_database_command_with_outcome`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DbCommandOutcome {
    /// Set when a Read-mode `250` command targets a `9_100_000..=9_199_999`
    /// (`VarAddress::ActorProp`) destination so the VM can apply the mutation to the live `MapScene`.
    pub actor_write: Option<(i32, u8, i32)>,
    /// Optional `(diagnostic_code, message)` emitted in [`ExecutionMode::Compat`] when a `250`
    /// command targets an out-of-bounds database bank/type/row/field (Read degrades to `0`/`""`;
    /// Mutable/User Write degrades to a bounds-checked no-op).
    pub warning: Option<(&'static str, String)>,
}

/// Decoded RGBA image tuple `(width, height, rgba_bytes)` returned by `AssetHost::decode_image_rgba`.
pub(super) type DecodedRgbaImage = (u32, u32, Vec<u8>);

/// Optional live runtime subsystem references passed into `op=122` (`0x40200` / `0x500`)
/// special queries that inspect pictures, map tiles/events, or save caches.
#[derive(Default)]
pub struct SpecialQueryContext<'a> {
    pub pictures: Option<&'a crate::picture::PictureManager>,
    pub scene: Option<&'a mut crate::scene::MapScene>,
    pub save_read_cache: Option<&'a mut crate::save::SaveReadCache>,
}

/// Native WOLF `Sys[84]` (`画面サイズ`, IDA `sub_9D08D0 case 84`) screen-size class:
/// `0` = `320×240`, `1` = `640×480`, `2` = `800×600`, `-1` = any other custom/HD resolution
/// (so HD games like `1024×576` fall back to `Sys[116]×Sys[117]` instead of clipping to `800px`).
pub const fn wolf_screen_size_class(viewport: [u32; 2]) -> i32 {
    match viewport {
        [320, 240] => 0,
        [640, 480] => 1,
        [800, 600] => 2,
        _ => -1,
    }
}

/// Native WOLF DirectInput keycode (`Sys[52..=54] - 100`) to display name (`SysS[1..=3]`,
/// IDA `Game.exe 3.72` `sub_93FBD0`).
pub const fn wolf_dik_key_label(dik: u8) -> &'static str {
    match dik {
        1 => "ESC",
        2 => "1",
        3 => "2",
        4 => "3",
        5 => "4",
        6 => "5",
        7 => "6",
        8 => "7",
        9 => "8",
        10 => "9",
        11 => "0",
        12 => "-",
        13 | 144 => "^",
        14 => "BS",
        15 => "TAB",
        16 => "Q",
        17 => "W",
        18 => "E",
        19 => "R",
        20 => "T",
        21 => "Y",
        22 => "U",
        23 => "I",
        24 => "O",
        25 => "P",
        26 | 145 => "@",
        27 => "[",
        28 => "Enter",
        29 => "L-Ctrl",
        30 => "A",
        31 => "S",
        32 => "D",
        33 => "F",
        34 => "G",
        35 => "H",
        36 => "J",
        37 => "K",
        38 => "L",
        39 => ";",
        40 | 146 => ":",
        42 => "L-Shift",
        43 => "]",
        44 => "Z",
        45 => "X",
        46 => "C",
        47 => "V",
        48 => "B",
        49 => "N",
        50 => "M",
        51 => ",",
        52 => ".",
        53 => "/",
        54 => "R-Shift",
        55 => "Num *",
        56 => "L-Alt",
        57 => "SPACE",
        58 => "Caps",
        59 => "F1",
        60 => "F2",
        61 => "F3",
        62 => "F4",
        63 => "F5",
        64 => "F6",
        65 => "F7",
        66 => "F8",
        67 => "F9",
        68 => "F10",
        69 => "NumLock",
        70 => "Scroll",
        71 => "Num 7",
        72 => "Num 8",
        73 => "Num 9",
        74 => "Num -",
        75 => "Num 4",
        76 => "Num 5",
        77 => "Num 6",
        78 => "Num +",
        79 => "Num 1",
        80 => "Num 2",
        81 => "Num 3",
        82 => "Num 0",
        83 => "Num .",
        87 => "F11",
        88 => "F12",
        125 => "\\",
        156 => "Num Enter",
        157 => "R-Ctrl",
        181 => "Num /",
        184 => "R-Alt",
        197 => "Pause",
        199 => "HOME",
        200 => "↑",
        201 => "PageUp",
        203 => "←",
        205 => "→",
        207 => "END",
        208 => "↓",
        209 => "PageDown",
        210 => "INS",
        211 => "DEL",
        _ => "???",
    }
}

/// Native WOLF gamepad button code (`Sys[55..=57]` in `301..=320`) to display name (`SysS[4..=6]`,
/// IDA `Game.exe 3.72` `sub_9A57D0` / `0xC4DF60`).
pub const fn wolf_pad_button_label(code: i32) -> &'static str {
    wolf_pad_button_label_localized(code, false)
}

/// Locale-aware WOLF gamepad button display label (`"Button 1..20"` on non-Japanese locales per
/// `Game.exe` `0x7c23d8`, `"ボタン1..20"` on Japanese).
pub const fn wolf_pad_button_label_localized(code: i32, ascii: bool) -> &'static str {
    if ascii {
        match code {
            301 => "Button 1",
            302 => "Button 2",
            303 => "Button 3",
            304 => "Button 4",
            305 => "Button 5",
            306 => "Button 6",
            307 => "Button 7",
            308 => "Button 8",
            309 => "Button 9",
            310 => "Button 10",
            311 => "Button 11",
            312 => "Button 12",
            313 => "Button 13",
            314 => "Button 14",
            315 => "Button 15",
            316 => "Button 16",
            317 => "Button 17",
            318 => "Button 18",
            319 => "Button 19",
            320 => "Button 20",
            _ => "",
        }
    } else {
        match code {
            301 => "ボタン1",
            302 => "ボタン2",
            303 => "ボタン3",
            304 => "ボタン4",
            305 => "ボタン5",
            306 => "ボタン6",
            307 => "ボタン7",
            308 => "ボタン8",
            309 => "ボタン9",
            310 => "ボタン10",
            311 => "ボタン11",
            312 => "ボタン12",
            313 => "ボタン13",
            314 => "ボタン14",
            315 => "ボタン15",
            316 => "ボタン16",
            317 => "ボタン17",
            318 => "ボタン18",
            319 => "ボタン19",
            320 => "ボタン20",
            _ => "",
        }
    }
}

impl WorldState {
    /// Creates a new `WorldState` with deterministic default seed (`1`) and `100%` audio master volumes.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a compact save-snapshot clone omitting unmodified `System`/`User` database tables.
    pub fn clone_for_snapshot(&self) -> Self {
        Self {
            databases: self.databases.to_snapshot_bank(),
            globals: self.globals.clone(),
            commons: self.commons.clone(),
            events: self.events.clone(),
            map_events: self.map_events.clone(),
            systems: self.systems.clone(),
            rng: self.rng,
            execution_mode: self.execution_mode,
            active_map_id: self.active_map_id,
            actor_props: self.actor_props.clone(),
            actor_graphics: self.actor_graphics.clone(),
            actor_names: self.actor_names.clone(),
            common_event_names: self.common_event_names.clone(),
            default_line_spacing: self.default_line_spacing,
            spacing_scale: self.spacing_scale,
            default_char_spacing_squeeze: self.default_char_spacing_squeeze,
            icon_table: BTreeMap::new(),
            xy_arrays_num: self.xy_arrays_num.clone(),
            xy_arrays_str: self.xy_arrays_str.clone(),
            virtual_dirs: self.virtual_dirs.clone(),
            dirty_audio_sys_vars: 0,
            dirty_camera_sys_vars: 0,
            pending_actor_graphic_writes: Vec::new(),
            behavior_version: self.behavior_version,
            clock_base_secs: self.clock_base_secs,
            local_tz_offset_secs: self.local_tz_offset_secs,
            wall_clock_utc_secs: None,
            modern_ui_layout: self.modern_ui_layout,
            game_language_id: self.game_language_id,
            is_utf8: self.is_utf8,
            text_encoding: self.text_encoding,
            db_250_type_coercion: self.db_250_type_coercion,
            numpad_diagonal_enabled: self.numpad_diagonal_enabled,
            ascii_ui_labels: self.ascii_ui_labels,
            dirty_unexpanded_strings: self.dirty_unexpanded_strings.clone(),
            script_mouse_override: None,
            pending_compat_diagnostics: Vec::new(),
            image_rgba_cache: VecDeque::new(),
            current_exec_location: None,
            text_hook: None,
            active_slice_vars: BTreeSet::new(),
            translated_string_vars: BTreeSet::new(),
        }
    }

    /// Installs or clears the read-only `RTXTTHK1` display-boundary translation hook, immediately
    /// refreshing engine-synthesized `SysS[4..=6]` pad binding labels from `Sys[55..=57]`.
    pub fn set_text_hook(&mut self, hook: Option<Arc<crate::text_hook::TextHook>>) {
        self.text_hook = hook;
        self.active_slice_vars.clear();
        self.translated_string_vars.clear();
        self.refresh_pad_binding_labels();
    }

    /// Borrows the active `RTXTTHK1` display-boundary translation hook, if loaded.
    #[inline]
    pub fn text_hook(&self) -> Option<&crate::text_hook::TextHook> {
        self.text_hook.as_deref()
    }

    /// Records `dir` and all of its non-empty ancestor directory prefixes in [`Self::virtual_dirs`].
    pub fn record_virtual_dir(&mut self, dir: &str) {
        if let Ok(norm) = crate::host::normalize_virtual_dir_path(dir)
            && !norm.is_empty()
        {
            let mut cur = norm.as_str();
            loop {
                if self.virtual_dirs.len() >= 1_024 && !self.virtual_dirs.contains(cur) {
                    break;
                }
                self.virtual_dirs.insert(cur.to_owned());
                match cur.rsplit_once('/') {
                    Some((parent, _)) if !parent.is_empty() => cur = parent,
                    _ => break,
                }
            }
        }
    }

    /// Records all ancestor directory prefixes of a normalized file path (e.g. `"Save/shots/a.png"`
    /// -> `"save/shots"` and `"save"`).
    pub fn record_virtual_parent_dirs(&mut self, file_path: &str) {
        if let Some((parent, _)) = file_path.rsplit_once('/')
            && !parent.is_empty()
        {
            self.record_virtual_dir(parent);
        }
    }

    /// Reads WOLF's rich-text color palette from `SysDatabase` type 12 (rows `0..N`, RGB fields
    /// `0..=2` clamped to `0..=255`). Falls back to [`crate::rich_text::DEFAULT_TEXT_PALETTE`]
    /// when `SysDatabase` type 12 is absent or empty.
    pub fn text_color_palette(&self) -> Vec<[u8; 3]> {
        let Ok(rows) = self.databases.row_count(DatabaseKind::System, 12) else {
            return crate::rich_text::DEFAULT_TEXT_PALETTE.to_vec();
        };
        if rows <= 0 {
            return crate::rich_text::DEFAULT_TEXT_PALETTE.to_vec();
        }
        let mut colors = Vec::with_capacity(rows as usize);
        for row in 0..(rows as usize) {
            let r = self
                .databases
                .read_number(DatabaseAddress {
                    kind: DatabaseKind::System,
                    type_id: 12,
                    row,
                    field: 0,
                })
                .unwrap_or(255)
                .clamp(0, 255) as u8;
            let g = self
                .databases
                .read_number(DatabaseAddress {
                    kind: DatabaseKind::System,
                    type_id: 12,
                    row,
                    field: 1,
                })
                .unwrap_or(255)
                .clamp(0, 255) as u8;
            let b = self
                .databases
                .read_number(DatabaseAddress {
                    kind: DatabaseKind::System,
                    type_id: 12,
                    row,
                    field: 2,
                })
                .unwrap_or(255)
                .clamp(0, 255) as u8;
            colors.push([r, g, b]);
        }
        if colors.is_empty() {
            crate::rich_text::DEFAULT_TEXT_PALETTE.to_vec()
        } else {
            colors
        }
    }

    /// Switches active map storage, saving the outgoing map's event self-variables into
    /// `map_events` and restoring the incoming map's event self-variables.
    pub fn set_active_map(&mut self, map_id: u32) {
        if self.active_map_id == Some(map_id) {
            return;
        }
        if let Some(prev_map) = self.active_map_id {
            let prev_events = std::mem::take(&mut self.events);
            for (event_id, slots) in prev_events {
                self.map_events.insert((prev_map, event_id), slots);
            }
        }
        let mut next_events = BTreeMap::new();
        let keys: Vec<(u32, u32)> = self
            .map_events
            .keys()
            .copied()
            .filter(|&(m, _)| m == map_id)
            .collect();
        for key in keys {
            if let Some(slots) = self.map_events.remove(&key) {
                next_events.insert(key.1, slots);
            }
        }
        self.events = next_events;
        self.active_map_id = Some(map_id);
    }

    /// Reads an arbitrary map event self variable, checking active map first and persisted maps second.
    pub fn map_event_number(&self, map_id: u32, event_id: u32, slot: i32) -> i32 {
        if self.active_map_id == Some(map_id) {
            self.events.get(&event_id).map_or(0, |s| s.number(slot))
        } else {
            self.map_events
                .get(&(map_id, event_id))
                .map_or(0, |s| s.number(slot))
        }
    }

    /// Writes a map event self variable for an explicit `(map_id, event_id, slot)`.
    pub fn set_map_event_number(&mut self, map_id: u32, event_id: u32, slot: i32, value: i32) {
        if self.active_map_id == Some(map_id) {
            self.events
                .entry(event_id)
                .or_default()
                .set_number(slot, value);
        } else {
            self.map_events
                .entry((map_id, event_id))
                .or_default()
                .set_number(slot, value);
        }
    }
}

#[cfg(test)]
mod tests;
