use serde::{Deserialize, Serialize};

use crate::encoding::WolfString;
use crate::error::{DataError, Domain, Result};
use crate::lz4;
use crate::reader::{
    ParseOptions, Parsed, Reader, Span, check_stored_limit, strip_guidelines_notice,
};

const DB_MAGIC_HEAD: &[u8; 6] = &[0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C];
const DB_MAGIC_TAIL: &[u8; 3] = &[0x46, 0x4D, 0x00];
const DB_TYPE_SEPARATOR: [u8; 4] = [0xFE, 0xFF, 0xFF, 0xFF];
/// Inclusive start of WOLF `DatabaseType::tag` range carrying an extra metadata string in `.dat`
/// files (`Game.exe` 3.72 `0x6aeea8` & `woditor.wasm` 3.734 `f10224:3245`: `100_000..200_000`).
const DB_EXTRA_STRING_TAG_MIN: u32 = 100_000;
const DB_EXTRA_STRING_TAG_MAX_EXCL: u32 = 200_000;

/// Parsed WOLF database (`DataBase.dat`, `SysDatabase.dat`, or `CDataBase.dat`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Database {
    /// Format version byte (`0xC0..=0xC3` uncompressed, `0xC4` LZ4-compressed).
    pub version: u8,
    /// `true` when header byte 6 is `0x55` (`'U'`, WOLF 3.x UTF-8); `false` for `0x00` (WOLF 2.x).
    pub is_utf8: bool,
    /// Whether the body was LZ4-compressed (`version == 0xC4`).
    pub compressed: bool,
    /// Whether the optional 62-byte encrypted guidelines notice preceded the header.
    pub had_guidelines_notice: bool,
    pub types: Vec<DatabaseType>,
    pub terminator: u8,
}

/// One database type (table) containing column definitions and rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatabaseType {
    pub span: Span,
    /// Type header tag (tags in `100_000..200_000` carry an extra metadata string in `.dat` files).
    pub tag: u32,
    /// Extra metadata string present in `.dat` files when `tag` is in `100_000..200_000`.
    pub extra: Option<WolfString>,
    /// Raw field index descriptors:
    /// - `1000..2000`: integer column at slot `field - 1000`
    /// - `>= 2000`: string column at slot `field - 2000`
    /// - `< 1000` (e.g. `0`): unused/ignored legacy integer slot
    pub fields: Vec<u32>,
    pub rows: Vec<DatabaseRow>,
}

/// One data row inside a `DatabaseType`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatabaseRow {
    pub span: Span,
    pub integers: Vec<i32>,
    pub strings: Vec<WolfString>,
}

impl DatabaseType {
    /// Read the integer value at `(row, field)` using the column descriptor table.
    pub fn integer(&self, row: usize, field: usize) -> Option<i32> {
        let code = *self.fields.get(field)?;
        let slot = code.checked_sub(1000)?;
        if slot >= 1000 {
            return None;
        }
        self.rows.get(row)?.integers.get(slot as usize).copied()
    }

    /// Read the string value at `(row, field)` using the column descriptor table.
    pub fn string(&self, row: usize, field: usize) -> Option<&WolfString> {
        let code = *self.fields.get(field)?;
        let slot = code.checked_sub(2000)?;
        self.rows.get(row)?.strings.get(slot as usize)
    }

    /// Return `Some(true)` for a string field, `Some(false)` for an integer field, or `None`
    /// if `field` is out of range or invalid (`< 1000`).
    pub fn is_string_field(&self, field: usize) -> Option<bool> {
        let code = *self.fields.get(field)?;
        if code >= 2000 {
            Some(true)
        } else if code >= 1000 {
            Some(false)
        } else {
            None
        }
    }
}

/// Parse a WOLF 2.x (`0xC0..=0xC3` uncompressed) or WOLF 3.x (`0xC4` LZ4) `.dat` database file.
pub fn parse_database(input: &[u8], options: &ParseOptions) -> Result<Parsed<Database>> {
    check_stored_limit(input, &options.limits)?;
    let (stripped, had_guidelines_notice) = strip_guidelines_notice(input);

    let mut header = Reader::new(
        stripped,
        0,
        Domain::Stored,
        &options.limits,
        options.encoding,
        false,
    )?;

    header.expect(DB_MAGIC_HEAD)?;
    let enc_pos = header.pos();
    let enc_byte = header.u8()?;
    let is_utf8 = match enc_byte {
        0x00 => false,
        0x55 => true,
        other => {
            return Err(DataError::parse(
                enc_pos,
                Domain::Stored,
                format!("invalid database encoding flag 0x{other:02x} (expected 0x00 or 0x55)"),
            ));
        }
    };
    header.expect(DB_MAGIC_TAIL)?;

    let ver_pos = header.pos();
    let version = header.u8()?;
    let compressed = match version {
        0xC0..=0xC3 => false,
        0xC4 => true,
        other => {
            return Err(DataError::parse(
                ver_pos,
                Domain::Stored,
                format!("unsupported database version 0x{other:02x} (expected 0xC0..=0xC4)"),
            ));
        }
    };

    let reconstructed = if compressed {
        lz4::reconstruct(stripped, 11, &options.limits)?
    } else {
        if stripped.len() > options.limits.max_decoded_bytes {
            return Err(DataError::BudgetExceeded {
                offset: 0,
                domain: Domain::Stored,
                kind: "decoded_bytes",
                actual: stripped.len(),
                limit: options.limits.max_decoded_bytes,
            });
        }
        stripped.to_vec()
    };

    let mut r = Reader::new(
        &reconstructed,
        11,
        Domain::Reconstructed,
        &options.limits,
        options.encoding,
        is_utf8,
    )?;

    let types = r.vector(12, parse_database_type)?;

    let term_pos = r.pos();
    let terminator = r.u8()?;
    if terminator != version {
        return Err(DataError::parse(
            term_pos,
            Domain::Reconstructed,
            format!(
                "database terminator mismatch: got 0x{terminator:02x}, expected 0x{version:02x}"
            ),
        ));
    }
    r.eof()?;

    let mut db = Database {
        version,
        is_utf8,
        compressed,
        had_guidelines_notice,
        types,
        terminator,
    };
    if !is_utf8 && options.encoding == crate::encoding::TextEncoding::Auto {
        let mut all_strings = Vec::new();
        for ty in &mut db.types {
            for row in &mut ty.rows {
                all_strings.extend(row.strings.iter_mut());
            }
        }
        crate::encoding::harmonize_legacy_cjk_with_hint(all_strings, options.cjk_hint);
    }

    Ok(Parsed {
        value: db,
        reconstructed,
    })
}

fn parse_database_type(r: &mut Reader<'_>) -> Result<DatabaseType> {
    let start = r.pos();
    r.expect(&DB_TYPE_SEPARATOR)?;
    let tag = r.u32()?;
    let field_count = r.count()?;
    let extra = if (DB_EXTRA_STRING_TAG_MIN..DB_EXTRA_STRING_TAG_MAX_EXCL).contains(&tag) {
        Some(r.string()?)
    } else {
        None
    };

    let mut fields = r.vec_capacity(field_count, 4)?;
    for _ in 0..field_count {
        fields.push(r.u32()?);
    }

    let string_count = fields.iter().filter(|&&f| f >= 2000).count();
    let int_count = field_count - string_count;

    // Validate field slot indices while allowing legacy 0-coded unused slots observed in 2.x.
    for &field in &fields {
        let valid = field == 0
            || ((1000..2000).contains(&field) && ((field - 1000) as usize) < int_count)
            || (field >= 2000 && ((field - 2000) as usize) < string_count);
        if !valid {
            return Err(r.error(format!("invalid database field encoding {field}")));
        }
    }

    let min_row_bytes = field_count
        .checked_mul(4)
        .ok_or_else(|| r.error("database row byte count overflow"))?;

    let rows = r.vector(min_row_bytes, |r| {
        let row_start = r.pos();
        let mut integers = r.vec_capacity(int_count, 4)?;
        for _ in 0..int_count {
            integers.push(r.i32()?);
        }
        let mut strings = r.vec_capacity(string_count, 4)?;
        for _ in 0..string_count {
            strings.push(r.string()?);
        }
        Ok(DatabaseRow {
            span: r.span(row_start),
            integers,
            strings,
        })
    })?;

    Ok(DatabaseType {
        span: r.span(start),
        tag,
        extra,
        fields,
        rows,
    })
}

/// Optional `.project` schema companion (`DataBase.project`, `SysDatabase.project`, `CDataBase.project`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatabaseProject {
    pub types: Vec<DatabaseProjectType>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatabaseProjectType {
    pub span: Span,
    pub name: WolfString,
    pub description: WolfString,
    pub fields: Vec<DatabaseProjectField>,
    pub row_names: Vec<WolfString>,
    pub raw_field_type_list_size: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatabaseProjectField {
    pub name: WolfString,
    pub field_type: u8,
    pub memo: WolfString,
    pub string_args: Vec<WolfString>,
    pub int_args: Vec<i32>,
    pub default_value: i32,
}

/// Parse a WOLF database `.project` schema file.
///
/// Because `.project` files have no magic/encoding header, pass `is_utf8` (e.g. from the paired
/// `.dat` file's `Database::is_utf8`) together with `ParseOptions`.
pub fn parse_database_project(
    input: &[u8],
    is_utf8: bool,
    options: &ParseOptions,
) -> Result<DatabaseProject> {
    check_stored_limit(input, &options.limits)?;
    let (bytes, _) = strip_guidelines_notice(input);
    let mut r = Reader::new(
        bytes,
        0,
        Domain::Stored,
        &options.limits,
        options.encoding,
        is_utf8,
    )?;

    let types = r.vector(16, |r| {
        let start = r.pos();
        let name = r.string()?;
        let field_names = r.vector(4, Reader::string)?;
        let row_names = r.vector(4, Reader::string)?;
        let description = r.string()?;

        let field_type_list_size = r.count()?;
        let raw_types = r.blob(field_type_list_size)?;

        let memos = r.vector(4, Reader::string)?;
        let string_args_list = r.vector(4, |r| r.vector(4, Reader::string))?;
        let int_args_list = r.vector(4, |r| r.vector(4, Reader::i32))?;
        let defaults = r.vector(4, Reader::i32)?;

        let mut fields = Vec::with_capacity(field_names.len());
        let mut memos_iter = memos.into_iter();
        let mut str_args_iter = string_args_list.into_iter();
        let mut int_args_iter = int_args_list.into_iter();
        let mut defaults_iter = defaults.into_iter();

        for (idx, field_name) in field_names.into_iter().enumerate() {
            let empty_span = Span::new(field_name.span.end, field_name.span.end);
            let enc = field_name.encoding;
            fields.push(DatabaseProjectField {
                name: field_name,
                field_type: raw_types.get(idx).copied().unwrap_or(0),
                memo: memos_iter
                    .next()
                    .unwrap_or_else(|| WolfString::empty(empty_span, enc)),
                string_args: str_args_iter.next().unwrap_or_default(),
                int_args: int_args_iter.next().unwrap_or_default(),
                default_value: defaults_iter.next().unwrap_or(0),
            });
        }

        Ok(DatabaseProjectType {
            span: r.span(start),
            name,
            description,
            fields,
            row_names,
            raw_field_type_list_size: field_type_list_size,
        })
    })?;

    r.eof()?;
    let mut project = DatabaseProject { types };
    if !is_utf8 && options.encoding == crate::encoding::TextEncoding::Auto {
        let mut all_strings = Vec::new();
        for ty in &mut project.types {
            all_strings.push(&mut ty.name);
            all_strings.push(&mut ty.description);
            all_strings.extend(ty.row_names.iter_mut());
            for field in &mut ty.fields {
                all_strings.push(&mut field.name);
                all_strings.push(&mut field.memo);
                all_strings.extend(field.string_args.iter_mut());
            }
        }
        crate::encoding::harmonize_legacy_cjk_with_hint(all_strings, options.cjk_hint);
    }
    Ok(project)
}
