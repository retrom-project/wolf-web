use wolf_core::rich_text::{InlineImageSlice, parse_inline_image_spec};
use wolf_data::{Database, RawCommand};

use super::commands::GameAuditContext;
use super::fonts_assets::contains_wolf_var_escape;
use super::report::AuditReport;
use super::types::{ParamDomainAudit, RichTextAudit};
use super::var_refs::record_var_ref;

const WINDOWS_PATH_EXTS: &[&str] = &[
    ".png", ".jpg", ".jpeg", ".bmp", ".gif", ".webp", ".ogg", ".wav", ".mp3", ".mid", ".midi",
    ".m4a", ".txt", ".csv", ".dat", ".sav", ".ini", ".mps", ".wolf", ".ttf", ".otf", ".ttc",
    ".json", ".xml",
];

const RICH_TEXT_BRACKET_TOKENS: &[(&str, &str, &str, bool)] = &[
    // Rendered (`wolf-core::rich_text`) — longest prefix first
    ("\\imgS[", "rendered", "\\imgS[]", true),
    ("\\img[", "rendered", "\\img[]", true),
    ("\\isize[", "rendered", "\\isize[]", false),
    ("\\space[", "rendered", "\\space[]", false),
    ("\\font[", "rendered", "\\font[]", false),
    ("\\mx[", "rendered", "\\mx[]", false),
    ("\\my[", "rendered", "\\my[]", false),
    ("\\ax[", "rendered", "\\ax[]", false),
    ("\\ay[", "rendered", "\\ay[]", false),
    ("\\cE[", "rendered", "\\cE[]", false),
    ("\\cS[", "rendered", "\\cS[]", false),
    ("\\cR[", "rendered", "\\cR[]", false),
    ("\\wE[", "rendered", "\\wE[]", false),
    ("\\iS[", "rendered", "\\iS[]", false),
    ("\\f+[", "rendered", "\\f+[]", false),
    ("\\-[", "rendered", "\\-[]", false),
    ("\\f[", "rendered", "\\f[]", false),
    ("\\c[", "rendered", "\\c[]", false),
    ("\\w[", "rendered", "\\w[]", false),
    ("\\i[", "rendered", "\\i[]", false),
    ("\\r[", "rendered", "\\r[]", false),
    // Expanded (`wolf-core::world::expand_text`)
    ("\\cself[", "expanded", "\\cself[]", false),
    ("\\self[", "expanded", "\\self[]", false),
    ("\\sysS[", "expanded", "\\sysS[]", false),
    ("\\sys[", "expanded", "\\sys[]", false),
    ("\\udb[", "expanded", "\\udb[]", false),
    ("\\cdb[", "expanded", "\\cdb[]", false),
    ("\\sdb[", "expanded", "\\sdb[]", false),
    ("\\xyN[", "expanded", "\\xyN[]", false),
    ("\\xyn[", "expanded", "\\xyN[]", false),
    ("\\xy[", "expanded", "\\xy[]", false),
    ("\\v[", "expanded", "\\v[]", false),
    ("\\s[", "expanded", "\\s[]", false),
    // Parsed no-op / rendered (`wolf-core::rich_text`)
    ("\\at[", "noop_parsed", "\\at[]", false),
    ("\\sp[", "rendered", "\\sp[]", false),
    ("\\m[", "rendered", "\\m[]", false),
    // Known unrecognized / silently skipped in `rich_text.rs` or `world.rs`
    ("\\ev[", "unrecognized_skipped", "\\ev[]", false),
    ("\\slot[", "unrecognized_skipped", "\\slot[]", false),
    ("\\syss[", "unrecognized_skipped", "\\syss[]", false),
];

/// Returns `true` when `text` looks like a raw Windows asset/file path (`Dir\File.ext`)
/// or a partial directory-path fragment (`\itemSet\...`, `\Chapter00\`) rather than WOLF rich text.
fn looks_like_windows_file_path(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || !trimmed.contains('\\') || trimmed.contains('\n') {
        return false;
    }
    if trimmed.contains('[') {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if WINDOWS_PATH_EXTS.iter().any(|ext| lower.ends_with(ext)) {
        return true;
    }
    // Partial Windows subdirectory path fragment like `\itemSet\アイテム` or `\Chapter00\`
    if let Some(rest) = trimmed.strip_prefix('\\') {
        if rest.contains('\\') || rest.contains('/') {
            return true;
        }
        // Leading backslash followed directly by a non-ASCII character (Japanese subdir/file prefix)
        if rest.chars().next().is_some_and(|c| !c.is_ascii()) {
            return true;
        }
    }
    false
}

fn is_layout_sensitive_rich_text_token(tok: &str) -> bool {
    matches!(
        tok,
        "\\ax[]"
            | "\\ay[]"
            | "\\mx[]"
            | "\\my[]"
            | "\\f+[]"
            | "\\f[]"
            | "\\font[]"
            | "\\space[]"
            | "\\isize[]"
            | "\\iS[]"
    )
}

/// Exact WOLF rich-text & variable-expansion tokenizer mirroring `rich_text.rs` and `world.rs` (Wave 13 Surface 3).
/// Invokes `on_token(status, token, snippet)` where `status` is one of:
/// `"rendered"`, `"expanded"`, `"noop_parsed"`, `"unrecognized_skipped"`.
fn tokenize_wolf_rich_text(text: &str, mut on_token: impl FnMut(&'static str, String, String)) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let tail = &text[i..];
        if let Some(tag) = ["<L>", "<C>", "<R>"]
            .into_iter()
            .find(|t| tail.starts_with(t))
        {
            on_token("rendered", tag.to_owned(), tag.to_owned());
            i += tag.len();
            continue;
        }
        if bytes[i] != b'\\' {
            i += tail.chars().next().map_or(1, char::len_utf8);
            continue;
        }
        if i + 1 >= bytes.len() {
            break;
        }
        if bytes[i + 1] == b'\\' {
            i += 2;
            continue;
        }
        // Check indexed variable escapes `\v1[`..`\v9[` and `\s1[`..`\s9[` (`world.rs:expand_text`)
        if i + 3 < bytes.len()
            && matches!(bytes[i + 1], b'v' | b's')
            && (b'1'..=b'9').contains(&bytes[i + 2])
            && bytes[i + 3] == b'['
        {
            let tok = format!("\\{}{}[]", bytes[i + 1] as char, bytes[i + 2] as char);
            let snip_end = text.floor_char_boundary((i + 16).min(text.len()));
            on_token("expanded", tok, text[i..snip_end].to_owned());
            i += 4;
            continue;
        }
        // Check known bracketed tokens
        if let Some(&(prefix, status, tok, skip_to_close)) = RICH_TEXT_BRACKET_TOKENS
            .iter()
            .find(|(prefix, _, _, _)| tail.starts_with(prefix))
        {
            let snip_end = text.floor_char_boundary((i + 24).min(text.len()));
            on_token(status, tok.to_owned(), text[i..snip_end].to_owned());
            if skip_to_close && let Some(rel_close) = tail[prefix.len()..].find(']') {
                i += prefix.len() + rel_close + 1;
            } else {
                i += prefix.len();
            }
            continue;
        }
        // Check exact multi-char non-bracketed controls (`\A+`, `\A-`, `\sh+`, `\sh-`)
        if let Some((pat, status)) = [
            ("\\A+", "rendered"),
            ("\\A-", "rendered"),
            ("\\sh+", "rendered"),
            ("\\sh-", "rendered"),
        ]
        .into_iter()
        .find(|(p, _)| tail.starts_with(p))
        {
            on_token(status, pat.to_owned(), pat.to_owned());
            i += pat.len();
            continue;
        }
        // Check exact single-char rendered controls (`\E`, `\e`, `\N`, `\n`, `\>`, `\<`, `\|`, `\.`, `\!`, `\^`)
        if let Some(pat) = [
            "\\E", "\\e", "\\N", "\\n", "\\>", "\\<", "\\|", "\\.", "\\!", "\\^",
        ]
        .into_iter()
        .find(|p| tail.starts_with(p))
        {
            on_token("rendered", pat.to_owned(), pat.to_owned());
            i += 2;
            continue;
        }
        // Unknown bracketed identifier `\<ascii-alnum>[`
        let next = bytes[i + 1];
        if next.is_ascii_alphabetic() {
            let mut j = i + 1;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_')
                && j - i <= 10
            {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'[' {
                let tok = format!("\\{}[]", &text[i + 1..j]);
                let snip_end = text.floor_char_boundary((j + 12).min(text.len()));
                on_token("unrecognized_skipped", tok, text[i..snip_end].to_owned());
                i = j + 1;
                continue;
            }
        }
        // Non-ASCII character immediately after `\` is a Windows Japanese path separator (e.g. `\アイテム`), never a WOLF control escape.
        let ch = tail[1..].chars().next().unwrap_or('?');
        if !ch.is_ascii() {
            i += 1 + ch.len_utf8();
            continue;
        }
        // Unknown ASCII single-char `\X` (skip if clearly a Windows subpath segment `\dir\...` or `\dir/...`)
        let rest_after = &tail[1..];
        let seg_end = rest_after
            .find(['\\', '/', ' ', '\n', '['])
            .unwrap_or(rest_after.len());
        if seg_end >= 2
            && rest_after[..seg_end]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            && rest_after
                .as_bytes()
                .get(seg_end)
                .is_some_and(|&b| b == b'\\' || b == b'/')
        {
            i += 1 + seg_end;
            continue;
        }
        let tok = format!("\\{ch}");
        let snip_end = text.floor_char_boundary((i + 12).min(text.len()));
        on_token("unrecognized_skipped", tok, text[i..snip_end].to_owned());
        i += 1 + ch.len_utf8();
    }
}

/// Extracts the argument of every unescaped `\img[...]` / `\imgS[...]` token in `text`,
/// tracking nested `[...]` brackets so embedded variable escapes (e.g. `\img[<DIV/X3/Y4/\v[0]>a.png]`)
/// stay intact.
pub(super) fn for_each_inline_img_arg(text: &str, mut on_arg: impl FnMut(&str)) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 5 < bytes.len() {
        if bytes[i] == b'\\' {
            if bytes[i + 1] == b'\\' {
                i += 2;
                continue;
            }
            let tail = &text[i..];
            let prefix_len = if tail.starts_with("\\imgS[") {
                Some(6)
            } else if tail.starts_with("\\img[") {
                Some(5)
            } else {
                None
            };
            if let Some(plen) = prefix_len {
                let start = i + plen;
                let mut depth = 1usize;
                let mut j = start;
                let mut found_end = None;
                while j < bytes.len() {
                    match bytes[j] {
                        b'[' => depth += 1,
                        b']' => {
                            depth -= 1;
                            if depth == 0 {
                                found_end = Some(j);
                                break;
                            }
                        }
                        b'\n' | b'\r' => break,
                        _ => {}
                    }
                    j += 1;
                }
                if let Some(end) = found_end {
                    on_arg(&text[start..end]);
                    i = end + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
}

/// Extracts the argument of every unescaped `\se[...]` inline sound token in `text`.
pub(super) fn for_each_inline_se_arg(text: &str, mut on_arg: impl FnMut(&str)) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 4 < bytes.len() {
        if bytes[i] == b'\\' {
            if bytes[i + 1] == b'\\' {
                i += 2;
                continue;
            }
            if text[i..].starts_with("\\se[") {
                let start = i + 4;
                let mut depth = 1usize;
                let mut j = start;
                let mut found_end = None;
                while j < bytes.len() {
                    match bytes[j] {
                        b'[' => depth += 1,
                        b']' => {
                            depth -= 1;
                            if depth == 0 {
                                found_end = Some(j);
                                break;
                            }
                        }
                        b'\n' | b'\r' => break,
                        _ => {}
                    }
                    j += 1;
                }
                if let Some(end) = found_end {
                    on_arg(&text[start..end]);
                    i = end + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
}

fn has_non_positive_div_anime_param(body: &str) -> bool {
    let upper = body.to_ascii_uppercase();
    let Some(slash_y) = upper.find("/Y") else {
        return true;
    };
    let after_y = &body[slash_y + 2..];
    let Some(slash_third) = after_y.find('/') else {
        return true;
    };
    let Ok(x) = body[..slash_y].trim().parse::<i32>() else {
        return true;
    };
    let Ok(y) = after_y[..slash_third].trim().parse::<i32>() else {
        return true;
    };
    let Ok(z) = after_y[slash_third + 1..].trim().parse::<i32>() else {
        return true;
    };
    x <= 0 || y <= 0 || z <= 0
}

/// Classifies a `<...>` prefix inside `\img[...]` / `\imgS[...]`:
/// - `None` when `raw` does not start with `<` (plain image path).
/// - `Some((true, key))` for valid `<CUT/...>`, `<DIV/...>`, `<ANIME/...>` (including variable-parameterized forms).
/// - `Some((false, key))` for malformed known tags or unknown `<...>` prefixes.
fn classify_inline_image_tag(raw: &str) -> Option<(bool, String)> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('<') {
        return None;
    }
    let Some(gt) = trimmed.find('>') else {
        return Some((false, "malformed:unclosed_tag".to_owned()));
    };
    let tag = &trimmed[..=gt];
    let upper = tag.to_ascii_uppercase();
    if upper.starts_with("<CUT/X") {
        if contains_wolf_var_escape(tag) {
            return Some((true, "inline_img:dynamic:<CUT>".to_owned()));
        }
        return match parse_inline_image_spec(trimmed).kind {
            InlineImageSlice::Cut { x0, x1, y0, y1 } => {
                if x1 <= x0 || y1 <= y0 {
                    Some((false, "malformed:<CUT>:non_positive_extent".to_owned()))
                } else {
                    Some((true, "inline_img:<CUT/X..-../Y..-..>".to_owned()))
                }
            }
            _ => Some((false, "malformed:<CUT>:invalid_syntax".to_owned())),
        };
    }
    if upper.starts_with("<ANIME/X") {
        if contains_wolf_var_escape(tag) {
            return Some((true, "inline_img:dynamic:<ANIME>".to_owned()));
        }
        return match parse_inline_image_spec(trimmed).kind {
            InlineImageSlice::Anime { .. } => {
                if gt <= 8 || has_non_positive_div_anime_param(&trimmed[8..gt]) {
                    Some((false, "malformed:<ANIME>:non_positive_param".to_owned()))
                } else {
                    Some((true, "inline_img:<ANIME/X../Y../..>".to_owned()))
                }
            }
            _ => Some((false, "malformed:<ANIME>:invalid_syntax".to_owned())),
        };
    }
    if upper.starts_with("<DIV/X") {
        if contains_wolf_var_escape(tag) {
            return Some((true, "inline_img:dynamic:<DIV>".to_owned()));
        }
        return match parse_inline_image_spec(trimmed).kind {
            InlineImageSlice::Div { cols, rows, cell } => {
                if gt <= 6 || has_non_positive_div_anime_param(&trimmed[6..gt]) {
                    Some((false, "malformed:<DIV>:non_positive_param".to_owned()))
                } else if cell > cols.saturating_mul(rows) {
                    Some((false, "malformed:<DIV>:cell_out_of_range".to_owned()))
                } else {
                    Some((true, "inline_img:<DIV/X../Y../..>".to_owned()))
                }
            }
            _ => Some((false, "malformed:<DIV>:invalid_syntax".to_owned())),
        };
    }
    if upper.starts_with("<CUT") {
        return Some((false, "malformed:<CUT>:missing_X".to_owned()));
    }
    if upper.starts_with("<ANIME") {
        return Some((false, "malformed:<ANIME>:missing_X".to_owned()));
    }
    if upper.starts_with("<DIV") {
        return Some((false, "malformed:<DIV>:missing_X".to_owned()));
    }
    let body = &upper[1..gt];
    let head = body.split('/').next().unwrap_or(body);
    let end = head.floor_char_boundary(head.len().min(20));
    Some((false, format!("unknown:<{}>", &head[..end])))
}

/// Strips a recognized `<CUT/...>`, `<ANIME/...>`, or `<DIV/...>` prefix (including dynamic
/// variable-parameterized forms) from an inline image argument before checking VFS reachability.
///
/// Returns `None` when the argument starts with an unrecognized or unclosed `<...>` tag so
/// malformed tags are reported under `malformed_inline_image_tags` rather than as bogus filenames.
pub(super) fn strip_inline_image_tag_for_reachability(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('<') {
        return Some(trimmed);
    }
    let gt = trimmed.find('>')?;
    let spec = parse_inline_image_spec(trimmed);
    if spec.kind != InlineImageSlice::Full {
        return Some(trimmed[gt + 1..].trim());
    }
    let tag = &trimmed[..=gt];
    let upper = tag.to_ascii_uppercase();
    if (upper.starts_with("<CUT/X") || upper.starts_with("<ANIME/X") || upper.starts_with("<DIV/X"))
        && contains_wolf_var_escape(tag)
    {
        return Some(trimmed[gt + 1..].trim());
    }
    None
}

fn audit_inline_image_tags_in_text(
    audit: &mut RichTextAudit,
    game_label: &str,
    text: &str,
    source_fn: impl Fn(&str) -> String,
) {
    if !text.contains("\\img[") && !text.contains("\\imgS[") {
        return;
    }
    for_each_inline_img_arg(text, |arg| {
        if let Some((valid, key)) = classify_inline_image_tag(arg) {
            let map = if valid {
                &mut audit.inline_image_tags
            } else {
                &mut audit.malformed_inline_image_tags
            };
            map.entry(key)
                .or_default()
                .record(game_label, || source_fn(arg));
        }
    });
}

pub(super) fn audit_command_rich_text(
    report: &mut AuditReport,
    game_label: &str,
    loc_prefix: &str,
    ci: usize,
    cmd: &RawCommand,
    game_ctx: GameAuditContext,
) {
    let op = cmd.opcode;
    let is_display_text = match op {
        101 | 102 => true,
        150 => {
            let flags = cmd.args.first().copied().unwrap_or(0) as u32;
            flags.trailing_zeros() >= 4 && ((flags >> 4) & 0x0F) == 2
        }
        122 => {
            let flags = cmd.args.get(1).copied().unwrap_or(0) as u32;
            let subop = flags & 0x0F00;
            let src_mode = flags & 0x0F;
            src_mode == 0
                && !matches!(subop, 0x500 | 0x600 | 0x700)
                && !((flags & 0x40000) != 0 && subop == 0x200)
        }
        _ => false,
    };
    if !is_display_text {
        return;
    }

    let scale = game_ctx.effective_scale();
    let cfg14 = game_ctx.cfg14;
    for s in &cmd.strings {
        if op == 122 && looks_like_windows_file_path(&s.text) {
            continue;
        }
        tokenize_wolf_rich_text(&s.text, |status, tok, snip| {
            if tok == "\\f+[]" {
                report
                    .wolf3x_compat_audit
                    .signals
                    .entry("rich_text:font_size_delta".to_owned())
                    .or_default()
                    .record(game_label, || {
                        format!("{loc_prefix}[{ci}](op={op}):{snip:?}")
                    });
            }
            report
                .rich_text_audit
                .controls_by_status
                .entry(format!("{status}:{tok}"))
                .or_default()
                .record(game_label, || {
                    format!("{loc_prefix}[{ci}](op={op}):{snip:?}")
                });
            if is_layout_sensitive_rich_text_token(&tok) {
                report
                    .rich_text_audit
                    .scale_cfg14_matrix
                    .entry(format!("scale={scale},cfg14={cfg14}:{tok}"))
                    .or_default()
                    .record(game_label, || {
                        format!("{loc_prefix}[{ci}](op={op}):{snip:?}")
                    });
            }
        });
        audit_inline_image_tags_in_text(&mut report.rich_text_audit, game_label, &s.text, |arg| {
            format!("{loc_prefix}[{ci}](op={op}):{arg:?}")
        });
    }
}

pub(super) fn audit_database_rich_text(
    report: &mut AuditReport,
    game_label: &str,
    db_kind: &str,
    db: &Database,
) {
    let audit = &mut report.rich_text_audit;
    for (ti, ty) in db.types.iter().enumerate() {
        for (ri, row) in ty.rows.iter().enumerate() {
            for (fi, st) in row.strings.iter().enumerate() {
                if !db.is_utf8
                    && matches!(
                        st.encoding,
                        wolf_data::TextEncoding::Gbk | wolf_data::TextEncoding::Big5
                    )
                {
                    let (_, strict_err) = st.decode_with(st.encoding);
                    if strict_err {
                        report
                            .wolf3x_compat_audit
                            .signals
                            .entry("encoding:truncated_cjk_repaired".to_owned())
                            .or_default()
                            .record(game_label, || {
                                format!(
                                    "{game_label}:{db_kind}[{ti}][{ri}][{fi}]:{:?}",
                                    st.as_str()
                                )
                            });
                    }
                    if let Some(img_start) = st.text.find("\\img[")
                        && let Some(rel_end) = st.text[img_start + 5..].find(']')
                        && !st.text[img_start + 5..img_start + 5 + rel_end].is_ascii()
                    {
                        report
                            .wolf3x_compat_audit
                            .signals
                            .entry("encoding:mixed_img_cjk".to_owned())
                            .or_default()
                            .record(game_label, || {
                                format!(
                                    "{game_label}:{db_kind}[{ti}][{ri}][{fi}]:{:?}",
                                    st.as_str()
                                )
                            });
                    }
                }
                let text = st.as_str();
                if (!text.contains('\\') && !text.contains('<'))
                    || looks_like_windows_file_path(text)
                {
                    continue;
                }
                tokenize_wolf_rich_text(text, |status, tok, snip| {
                    audit
                        .db_controls_by_status
                        .entry(format!("{status}:{tok}"))
                        .or_default()
                        .record(game_label, || {
                            format!("{game_label}:{db_kind}[{ti}][{ri}][{fi}]:{snip:?}")
                        });
                });
                audit_inline_image_tags_in_text(audit, game_label, text, |arg| {
                    format!("{game_label}:{db_kind}[{ti}][{ri}][{fi}]:{arg:?}")
                });
            }
        }
    }
}

pub(super) fn audit_database_expansion_templates(
    audit: &mut ParamDomainAudit,
    game_label: &str,
    db_kind: &str,
    db: &Database,
) {
    const EXPANSION_TOKENS: &[(&str, &str)] = &[
        ("\\cself[", "\\cself[]"),
        ("\\self[", "\\self[]"),
        ("\\udb[", "\\udb[]"),
        ("\\cdb[", "\\cdb[]"),
        ("\\sdb[", "\\sdb[]"),
        ("\\sysS[", "\\sysS[]"),
        ("\\syss[", "\\sysS[]"),
        ("\\sys[", "\\sys[]"),
        ("\\ev[", "\\ev[]"),
        ("\\slot[", "\\slot[]"),
        ("\\s[", "\\s[]"),
        ("\\v[", "\\v[]"),
    ];
    for (ti, ty) in db.types.iter().enumerate() {
        for (ri, row) in ty.rows.iter().enumerate() {
            for (fi, st) in row.strings.iter().enumerate() {
                let text = st.as_str();
                if !text.contains('\\') {
                    continue;
                }
                for &(needle, label) in EXPANSION_TOKENS {
                    if text.contains(needle) {
                        let key = format!("{db_kind}:{label}");
                        audit.db_expansion_templates.entry(key).or_default().record(
                            game_label,
                            || {
                                let preview_end = text.floor_char_boundary(text.len().min(36));
                                format!(
                                    "{game_label}:{db_kind}[{ti}][{ri}][{fi}]:{:?}",
                                    &text[..preview_end]
                                )
                            },
                        );
                    }
                }
            }
        }
    }
}

pub(super) fn scan_text_control_codes(
    report: &mut AuditReport,
    game_label: &str,
    loc_prefix: &str,
    ci: usize,
    op: u32,
    text: &str,
    game_ctx: GameAuditContext,
) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            let start = i;
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            let tok = "@N".to_owned();
            report
                .text_control_codes
                .entry(tok)
                .or_default()
                .record(game_label, || {
                    format!("{loc_prefix}[{ci}](op={op}):{}", &text[start..j])
                });
            i = j;
            continue;
        }
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if next == b'\\' {
                i += 2;
                continue;
            }
            if next.is_ascii_alphabetic() {
                let mut j = i + 1;
                while j < bytes.len() && bytes[j].is_ascii_alphabetic() && j - i <= 8 {
                    j += 1;
                }
                let has_bracket = j < bytes.len() && bytes[j] == b'[';
                let code = if has_bracket {
                    format!("\\{}[]", &text[i + 1..j])
                } else {
                    format!("\\{}", &text[i + 1..j])
                };
                // Also capture \sys[N], \sysS[N] (system strings 9_900_000+N), and \s[N] references
                if has_bracket
                    && (code.eq_ignore_ascii_case("\\sys[]")
                        || code.eq_ignore_ascii_case("\\syss[]")
                        || code.eq_ignore_ascii_case("\\s[]"))
                    && let Some(close) = text[j + 1..].find(']')
                    && let Ok(num) = text[j + 1..j + 1 + close].trim().parse::<i32>()
                {
                    if code.eq_ignore_ascii_case("\\syss[]") && (0..=99_999).contains(&num) {
                        record_var_ref(report, game_label, 9_900_000 + num, false, || {
                            format!("{loc_prefix}[{ci}](op={op}):\\sysS[{num}]")
                        });
                    } else if code.eq_ignore_ascii_case("\\sys[]") && (0..=99_999).contains(&num) {
                        record_var_ref(report, game_label, 9_000_000 + num, false, || {
                            format!("{loc_prefix}[{ci}](op={op}):\\sys[{num}]")
                        });
                    } else if code.eq_ignore_ascii_case("\\s[]") && (0..=99_999).contains(&num) {
                        record_var_ref(report, game_label, 3_000_000 + num, false, || {
                            format!("{loc_prefix}[{ci}](op={op}):\\s[{num}]")
                        });
                    }
                }
                if game_ctx.has_scaled_cursor
                    && matches!(code.as_str(), "\\ax[]" | "\\ay[]" | "\\mx[]" | "\\my[]")
                {
                    report
                        .param_domain_audit
                        .scaled_320x240_cursor_controls
                        .entry(code.clone())
                        .or_default()
                        .record(game_label, || {
                            let end = (j + 12).min(text.len());
                            let end = text.floor_char_boundary(end);
                            format!("{loc_prefix}[{ci}](op={op}):{:?}", &text[i..end])
                        });
                }
                report
                    .text_control_codes
                    .entry(code)
                    .or_default()
                    .record(game_label, || {
                        let end = (j + 12).min(text.len());
                        let end = text.floor_char_boundary(end);
                        format!("{loc_prefix}[{ci}](op={op}):{:?}", &text[i..end])
                    });
                i = j;
                continue;
            } else {
                let ch = next as char;
                let code = format!("\\{ch}");
                report
                    .text_control_codes
                    .entry(code)
                    .or_default()
                    .record(game_label, || format!("{loc_prefix}[{ci}](op={op})"));
                i += 2;
                continue;
            }
        }
        i += 1;
    }
}
