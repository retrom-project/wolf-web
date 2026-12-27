use std::sync::Arc;

use super::{TEXT_HOOK_FLAG_FONT_PRIORITY, TEXT_HOOK_MAGIC, TEXT_HOOK_VERSION, TextHook};
use crate::arithmetic::{DatabaseAddress, DatabaseKind, StringVarAddress, VarAddress};
use crate::host::InputState;
use crate::vm::{FiberKind, ProgramId, ProgramLibrary, Vm, VmConfig, VmSubsystems};
use crate::world::{VarContext, WorldState};
use wolf_data::{
    CommonCondition, CommonEvent, CommonMetadata, CommonTail, Database, DatabaseProject,
    DatabaseProjectField, DatabaseProjectType, DatabaseRow, DatabaseType, RawCommand, Span,
    TextEncoding, WolfString,
};

fn encode_rthk(
    flags: u32,
    speakers: &[(&str, &str)],
    by_id: &[(&str, &str)],
    by_text: &[(&str, &str)],
) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(TEXT_HOOK_MAGIC);
    out.extend_from_slice(&TEXT_HOOK_VERSION.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    for section in [speakers, by_id, by_text] {
        out.extend_from_slice(&(section.len() as u32).to_le_bytes());
        for (k, v) in section {
            out.extend_from_slice(&(k.len() as u32).to_le_bytes());
            out.extend_from_slice(k.as_bytes());
            out.extend_from_slice(&(v.len() as u32).to_le_bytes());
            out.extend_from_slice(v.as_bytes());
        }
    }
    out
}

fn ws(s: &str) -> WolfString {
    WolfString {
        raw: s.as_bytes().to_vec(),
        text: s.to_owned(),
        encoding: TextEncoding::Utf8,
        span: Span::new(0, 0),
    }
}

fn cmd122(args: Vec<i32>, strings: Vec<&str>) -> RawCommand {
    RawCommand {
        span: Span::new(0, 0),
        opcode: 122,
        indent: 0,
        args,
        strings: strings.into_iter().map(ws).collect(),
        terminator: 0,
        movement: None,
        extension: None,
    }
}

fn common_ctx(common_id: u32) -> VarContext {
    VarContext {
        common_event: Some(common_id),
        ..VarContext::default()
    }
}

#[test]
fn typewriter_multiline_two_pass_preserves_waits_and_matches_pass1_and_pass2() {
    let jp = "「ごめんね、\\w[20]ごめんね…」\n\\w[40]\nわたしを暗い地下室に封じ込めるとき\n\\w[10]xxさまはそうやって泣いた";
    let zh = "「对不起，\\w[20]对不起…」\n\\w[40]\n把我封在黑暗的地下室里时\n\\w[10]xx大人就这样哭了起来";
    let hook = Arc::new(
        TextHook::parse(&encode_rthk(
            TEXT_HOOK_FLAG_FONT_PRIORITY,
            &[],
            &[],
            &[(jp, zh), ("一", "壹")],
        ))
        .unwrap(),
    );
    let mut world = WorldState::default();
    world.set_text_hook(Some(hook));
    let ctx = common_ctx(87);

    // cself[5] = jp; backup cself[9] = cself[5] (CE#87 pass 1 backup)
    world
        .execute_string_command(&cmd122(vec![1_600_005, 0], vec![jp]), ctx, None)
        .unwrap();
    world
        .execute_string_command(&cmd122(vec![1_600_009, 1, 1_600_005], vec![]), ctx, None)
        .unwrap();

    let run_pass = |w: &mut WorldState| -> (Vec<String>, Vec<String>) {
        let mut drawn_lines = Vec::new();
        let mut wait_tokens = Vec::new();
        loop {
            // cself[6] = consume_line(cself[5])
            w.execute_string_command(
                &cmd122(vec![1_600_006, 0x301, 1_600_005], vec![]),
                ctx,
                None,
            )
            .unwrap();
            let line = w
                .read_string_with_ctx(
                    StringVarAddress::Common {
                        common_id: 87,
                        slot: 6,
                    },
                    ctx,
                )
                .unwrap();
            if line.is_empty() {
                break;
            }
            let mut rendered = String::new();
            loop {
                // cself[7] = consume_char(cself[6]) (atomic rich-text token for `\w[N]`)
                w.execute_string_command(
                    &cmd122(vec![1_600_007, 0x401, 1_600_006], vec![]),
                    ctx,
                    None,
                )
                .unwrap();
                let ch = w
                    .read_string_with_ctx(
                        StringVarAddress::Common {
                            common_id: 87,
                            slot: 7,
                        },
                        ctx,
                    )
                    .unwrap();
                if ch.is_empty() {
                    break;
                }
                if ch.starts_with("\\w[") {
                    wait_tokens.push(ch);
                    continue;
                }
                // op=150 single-glyph draw boundary: "\E\f[20]\cself[7]"
                let display = w
                    .translate_display_text("\\E\\f[20]\\cself[7]", ctx, None)
                    .unwrap();
                rendered.push_str(display.strip_prefix("\\E\\f[20]").unwrap());
            }
            drawn_lines.push(rendered);
        }
        (drawn_lines, wait_tokens)
    };

    let (pass1_lines, pass1_waits) = run_pass(&mut world);
    // Restore cself[5] = cself[9] for pass 2
    world
        .execute_string_command(&cmd122(vec![1_600_005, 1, 1_600_009], vec![]), ctx, None)
        .unwrap();
    let (pass2_lines, pass2_waits) = run_pass(&mut world);

    let expected_lines = vec![
        "「对不起，对不起…」".to_owned(),
        String::new(),
        "把我封在黑暗的地下室里时".to_owned(),
        "xx大人就这样哭了起来".to_owned(),
    ];
    let expected_waits = vec![
        "\\w[20]".to_owned(),
        "\\w[40]".to_owned(),
        "\\w[10]".to_owned(),
    ];
    assert_eq!(pass1_lines, expected_lines);
    assert_eq!(pass1_waits, expected_waits);
    assert_eq!(pass2_lines, pass1_lines);
    assert_eq!(pass2_waits, pass1_waits);
}

#[test]
fn in_place_delimiter_trim_preserves_translated_slice_tracking() {
    // Simulates CE#71/CE#68 parsing `/w[20]` inside a translated line via `0x000` copy +
    // `0xA00`/`0xB00` delimiter trims on `]`, followed by a shared kanji ("一") that also
    // exists as a 1-char key in `by_text`.
    let hook = Arc::new(
        TextHook::parse(&encode_rthk(
            TEXT_HOOK_FLAG_FONT_PRIORITY,
            &[],
            &[],
            &[("前に/w[20]一歩", "向前/w[20]一步"), ("一", "壹")],
        ))
        .unwrap(),
    );
    let mut world = WorldState::default();
    world.set_text_hook(Some(hook));
    let ctx = common_ctx(71);

    world
        .execute_string_command(
            &cmd122(vec![1_600_006, 0], vec!["前に/w[20]一歩"]),
            ctx,
            None,
        )
        .unwrap();

    let mut rendered = String::new();
    let mut parsed_waits = Vec::new();
    loop {
        world
            .execute_string_command(
                &cmd122(vec![1_600_007, 0x401, 1_600_006], vec![]),
                ctx,
                None,
            )
            .unwrap();
        let ch = world
            .read_string_with_ctx(
                StringVarAddress::Common {
                    common_id: 71,
                    slot: 7,
                },
                ctx,
            )
            .unwrap();
        if ch.is_empty() {
            break;
        }
        if ch == "/" {
            // Pop 'w', copy cself[6]->cself[7], slice before ']', pop '[', slice cself[6] after ']'
            world
                .execute_string_command(
                    &cmd122(vec![1_600_007, 0x401, 1_600_006], vec![]),
                    ctx,
                    None,
                )
                .unwrap();
            world
                .execute_string_command(&cmd122(vec![1_600_007, 1, 1_600_006], vec![]), ctx, None)
                .unwrap();
            world
                .execute_string_command(&cmd122(vec![1_600_007, 0xA00], vec!["]"]), ctx, None)
                .unwrap();
            world
                .execute_string_command(
                    &cmd122(vec![1_600_008, 0x401, 1_600_007], vec![]),
                    ctx,
                    None,
                )
                .unwrap();
            let num = world
                .read_string_with_ctx(
                    StringVarAddress::Common {
                        common_id: 71,
                        slot: 7,
                    },
                    ctx,
                )
                .unwrap();
            parsed_waits.push(num);
            world
                .execute_string_command(&cmd122(vec![1_600_006, 0xB00], vec!["]"]), ctx, None)
                .unwrap();
            continue;
        }
        let disp = world
            .translate_display_text("\\E\\cself[7]", ctx, None)
            .unwrap();
        rendered.push_str(disp.strip_prefix("\\E").unwrap());
    }
    assert_eq!(parsed_waits, vec!["20"]);
    // Confirm "一" after `0xB00` was NOT re-translated to "壹"!
    assert_eq!(rendered, "向前一步");
}

#[test]
fn typewriter_single_line_and_custom_color_se_tags_and_template_match() {
    let hook = Arc::new(
        TextHook::parse(&encode_rthk(
            TEXT_HOOK_FLAG_FONT_PRIORITY,
            &[],
            &[],
            &[
                ("……かなしそうな顔", "……悲伤的表情"),
                (
                    "/c[11]/se[17]次の戦闘で得られる経験値が増えた！",
                    "/c[11]/se[17]下一场战斗获得的经验值增加了！",
                ),
                (
                    "/c[13][やり直しできる回数]あと\\cself[20]回\n/c[10]ゲームが正しく終了されませんでした",
                    "/c[13][可重试次数]剩余\\cself[20]次\n/c[10]游戏未能正常结束",
                ),
                ("一", "壹"),
                ("場", "错误单字"),
            ],
        ))
        .unwrap(),
    );
    let mut world = WorldState::default();
    world.set_text_hook(Some(hook));
    let ctx = common_ctx(71);

    // 1) Single-line passes untouched through 0x301, translates whole at 0x401, and suppresses
    //    1-char re-translation of "一" inside op=150!
    world
        .execute_string_command(
            &cmd122(
                vec![1_600_005, 0],
                vec!["/c[11]/se[17]次の戦闘で得られる経験値が増えた！"],
            ),
            ctx,
            None,
        )
        .unwrap();
    world
        .execute_string_command(
            &cmd122(vec![1_600_007, 0x301, 1_600_005], vec![]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(
        world
            .read_string_with_ctx(
                StringVarAddress::Common {
                    common_id: 71,
                    slot: 7,
                },
                ctx,
            )
            .unwrap(),
        "/c[11]/se[17]次の戦闘で得られる経験値が増えた！"
    );
    let mut chars = String::new();
    loop {
        world
            .execute_string_command(
                &cmd122(vec![1_600_008, 0x401, 1_600_007], vec![]),
                ctx,
                None,
            )
            .unwrap();
        let ch = world
            .read_string_with_ctx(
                StringVarAddress::Common {
                    common_id: 71,
                    slot: 8,
                },
                ctx,
            )
            .unwrap();
        if ch.is_empty() {
            break;
        }
        let disp = world
            .translate_display_text("\\c[11]\\cself[8]", ctx, None)
            .unwrap();
        chars.push_str(disp.strip_prefix("\\c[11]").unwrap());
    }
    assert_eq!(chars, "/c[11]/se[17]下一场战斗获得的经验值增加了！");

    // 2) Pre-expanded multi-line template with \cself[20] -> "3" translates whole at 0x301.
    world
        .execute_string_command(
            &cmd122(
                vec![1_600_005, 0],
                vec!["/c[13][やり直しできる回数]あと3回\n/c[10]ゲームが正しく終了されませんでした"],
            ),
            ctx,
            None,
        )
        .unwrap();
    world
        .execute_string_command(
            &cmd122(vec![1_600_007, 0x301, 1_600_005], vec![]),
            ctx,
            None,
        )
        .unwrap();
    let line1 = world
        .read_string_with_ctx(
            StringVarAddress::Common {
                common_id: 71,
                slot: 7,
            },
            ctx,
        )
        .unwrap();
    world
        .execute_string_command(
            &cmd122(vec![1_600_007, 0x301, 1_600_005], vec![]),
            ctx,
            None,
        )
        .unwrap();
    let line2 = world
        .read_string_with_ctx(
            StringVarAddress::Common {
                common_id: 71,
                slot: 7,
            },
            ctx,
        )
        .unwrap();
    assert_eq!(line1, "/c[13][可重试次数]剩余3次");
    assert_eq!(line2, "/c[10]游戏未能正常结束");
}

#[test]
fn non_dialogue_db_lists_paths_structured_data_and_suffixes_are_never_corrupted() {
    let hook = Arc::new(
        TextHook::parse(&encode_rthk(
            TEXT_HOOK_FLAG_FONT_PRIORITY,
            &[],
            &[],
            &[
                ("攻撃", "攻击"),
                ("氷結", "冰结"),
                ("うえ", "错误后缀"),
                ("SystemGraphic/タイトル.png", "不要翻译路径"),
                ("Data/save.sav", "不要翻译存档"),
                ("画像.png", "不要翻译图片名"),
                ("<array>\n攻撃\n</array>", "不要翻译结构"),
                ("冒険者", "冒险者"),
            ],
        ))
        .unwrap(),
    );
    let mut world = WorldState::default();
    world.set_text_hook(Some(hook));
    let ctx = common_ctx(136);

    // 1) Multi-line DB-key list "攻撃\n氷結": neither line 1 nor remaining line 2 translates!
    world
        .execute_string_command(&cmd122(vec![1_600_005, 0], vec!["攻撃\n氷結"]), ctx, None)
        .unwrap();
    world
        .execute_string_command(
            &cmd122(vec![1_600_006, 0x301, 1_600_005], vec![]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(
        world
            .read_string_with_ctx(
                StringVarAddress::Common {
                    common_id: 136,
                    slot: 6,
                },
                ctx,
            )
            .unwrap(),
        "攻撃"
    );
    world
        .execute_string_command(
            &cmd122(vec![1_600_006, 0x301, 1_600_005], vec![]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(
        world
            .read_string_with_ctx(
                StringVarAddress::Common {
                    common_id: 136,
                    slot: 6,
                },
                ctx,
            )
            .unwrap(),
        "氷結"
    );

    // 2) Single-line DB key with trailing newline "氷結\n" is untouched by 0x301!
    world
        .execute_string_command(&cmd122(vec![1_600_005, 0], vec!["氷結\n"]), ctx, None)
        .unwrap();
    world
        .execute_string_command(
            &cmd122(vec![1_600_006, 0x301, 1_600_005], vec![]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(
        world
            .read_string_with_ctx(
                StringVarAddress::Common {
                    common_id: 136,
                    slot: 6,
                },
                ctx,
            )
            .unwrap(),
        "氷結"
    );

    // 3) Asset paths, filenames, and <array> structured payloads are never translated by 0x301/0x401!
    for sample in [
        "SystemGraphic/タイトル.png",
        "Data/save.sav",
        "画像.png",
        "<array>\n攻撃\n</array>",
    ] {
        world
            .execute_string_command(&cmd122(vec![1_600_005, 0], vec![sample]), ctx, None)
            .unwrap();
        let mut rebuilt = String::new();
        loop {
            world
                .execute_string_command(
                    &cmd122(vec![1_600_006, 0x401, 1_600_005], vec![]),
                    ctx,
                    None,
                )
                .unwrap();
            let ch = world
                .read_string_with_ctx(
                    StringVarAddress::Common {
                        common_id: 136,
                        slot: 6,
                    },
                    ctx,
                )
                .unwrap();
            if ch.is_empty() {
                break;
            }
            rebuilt.push_str(&ch);
        }
        assert_eq!(rebuilt, sample, "non-dialogue input must not be translated");
    }
}

#[test]
fn unmatched_suffixes_stay_untranslated_and_vertical_char_loop_translates() {
    let hook = Arc::new(
        TextHook::parse(&encode_rthk(
            TEXT_HOOK_FLAG_FONT_PRIORITY,
            &[],
            &[],
            &[("うえ", "错误后缀"), ("冒険者", "冒险者")],
        ))
        .unwrap(),
    );
    let mut world = WorldState::default();
    world.set_text_hook(Some(hook));
    let ctx = common_ctx(136);

    // Unmatched string suffix ("あいうえ" -> tail "うえ") is never falsely translated mid-loop.
    world
        .execute_string_command(&cmd122(vec![1_600_005, 0], vec!["あいうえ"]), ctx, None)
        .unwrap();
    let mut rebuilt = String::new();
    loop {
        world
            .execute_string_command(
                &cmd122(vec![1_600_006, 0x401, 1_600_005], vec![]),
                ctx,
                None,
            )
            .unwrap();
        let ch = world
            .read_string_with_ctx(
                StringVarAddress::Common {
                    common_id: 136,
                    slot: 6,
                },
                ctx,
            )
            .unwrap();
        if ch.is_empty() {
            break;
        }
        rebuilt.push_str(&ch);
    }
    assert_eq!(rebuilt, "あいうえ");

    // Vertical-text char loop translates "冒険者" -> "冒\n险\n者\n".
    world
        .execute_string_command(&cmd122(vec![1_600_007, 0], vec!["冒険者"]), ctx, None)
        .unwrap();
    let mut vertical = String::new();
    loop {
        world
            .execute_string_command(
                &cmd122(vec![1_600_005, 0x401, 1_600_007], vec![]),
                ctx,
                None,
            )
            .unwrap();
        let ch = world
            .read_string_with_ctx(
                StringVarAddress::Common {
                    common_id: 136,
                    slot: 5,
                },
                ctx,
            )
            .unwrap();
        if ch.is_empty() {
            break;
        }
        vertical.push_str(&ch);
        vertical.push('\n');
    }
    assert_eq!(vertical, "冒\n险\n者\n");
}

fn setup_test_text_db(world: &mut WorldState, kind: DatabaseKind, cells: &[&str]) {
    let field_count = cells.len();
    let db = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![DatabaseType {
            span: Span::new(0, 0),
            tag: 100_000,
            extra: None,
            fields: (0..field_count).map(|i| 2000 + i as u32).collect(),
            rows: vec![DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![],
                strings: cells.iter().map(|s| ws(s)).collect(),
            }],
        }],
        terminator: 0xC4,
    };
    let proj = DatabaseProject {
        types: vec![DatabaseProjectType {
            span: Span::new(0, 0),
            name: ws("Texts"),
            description: ws(""),
            fields: (0..field_count)
                .map(|i| DatabaseProjectField {
                    name: ws(&format!("F{i}")),
                    field_type: 1,
                    memo: ws(""),
                    string_args: vec![],
                    int_args: vec![],
                    default_value: 0,
                })
                .collect(),
            row_names: vec![ws("Row0")],
            raw_field_type_list_size: field_count,
        }],
    };
    world.databases.load(kind, &db, Some(&proj)).unwrap();
}

fn make_common_event(
    id: u32,
    name: &str,
    commands: Vec<RawCommand>,
    return_var: Option<i32>,
) -> CommonEvent {
    CommonEvent {
        span: Span::new(0, 0),
        id,
        unknown1: 0,
        unknown2: [0; 7],
        condition: CommonCondition {
            flags: 0,
            encoded_lhs: 0,
            raw_rhs: 0,
            remaining: [0, 0],
        },
        name: ws(name),
        commands,
        metadata: CommonMetadata {
            unknown11: ws(""),
            description: ws(""),
            arg_names: vec![],
            arg_special_types: vec![],
            arg_choice_strings: vec![],
            arg_choice_values: vec![],
            unknown7: vec![],
            local_names: vec![],
            section_tail_marker: 0x91,
            unknown9: None,
            tail_marker: 0x92,
            tail: return_var.map(|rv| CommonTail {
                label: ws("ret"),
                return_var: rv,
            }),
        },
    }
}

fn raw_cmd_op(opcode: u32, args: Vec<i32>, strings: Vec<&str>) -> RawCommand {
    RawCommand {
        span: Span::new(0, 0),
        opcode,
        indent: 0,
        args,
        strings: strings.into_iter().map(ws).collect(),
        terminator: 0,
        movement: None,
        extension: None,
    }
}

#[test]
fn issue_144_append_indirect_copy_and_mixed_append_preserve_marker_safely() {
    let hook = Arc::new(
        TextHook::parse(&encode_rthk(
            TEXT_HOOK_FLAG_FONT_PRIORITY,
            &[],
            &[],
            &[
                ("前に一歩", "一歩向前"),
                ("一歩前", "一步向前"),
                ("一", "壹"),
                ("名前：", "姓名："),
                ("攻撃", "攻击"),
            ],
        ))
        .unwrap(),
    );
    let mut world = WorldState::default();
    world.set_text_hook(Some(hook));
    let ctx = VarContext::default();

    // Slice "一歩前" -> "一步向前"; first popped char S[1] = "一" (matches 1-char key "一" -> "壹").
    world
        .execute_string_command(&cmd122(vec![3_000_000, 0], vec!["一歩前"]), ctx, None)
        .unwrap();
    world
        .execute_string_command(
            &cmd122(vec![3_000_001, 0x401, 3_000_000], vec![]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(
        world.translate_display_text("\\s[1]", ctx, None).unwrap(),
        "一"
    );

    // 1) Isolated single-char append onto empty var via 0x101 (var), 0x100 (literal \s[1]), 0x102 (indirect)
    world
        .write_number(VarAddress::Global(0), 3_000_001, ctx)
        .unwrap();
    world
        .execute_string_command(
            &cmd122(vec![3_000_002, 0x101, 3_000_001], vec![]),
            ctx,
            None,
        )
        .unwrap();
    world
        .execute_string_command(&cmd122(vec![3_000_003, 0x100], vec!["\\s[1]"]), ctx, None)
        .unwrap();
    world
        .execute_string_command(
            &cmd122(vec![3_000_004, 0x102, 2_000_000], vec![]),
            ctx,
            None,
        )
        .unwrap();
    for slot in [2, 3, 4] {
        assert_eq!(
            world
                .translate_display_text(&format!("\\s[{slot}]"), ctx, None)
                .unwrap(),
            "一",
            "S[{slot}] must not double-translate single char after append"
        );
    }

    // 2) Indirect copy (0x002), literal-expanded copy (0x000), and indirect destination (0x011)
    world
        .write_number(VarAddress::Global(1), 3_000_008, ctx)
        .unwrap();
    world
        .execute_string_command(
            &cmd122(vec![3_000_006, 0x002, 2_000_000], vec![]),
            ctx,
            None,
        )
        .unwrap();
    world
        .execute_string_command(&cmd122(vec![3_000_007, 0x000], vec!["\\s[1]"]), ctx, None)
        .unwrap();
    world
        .execute_string_command(
            &cmd122(vec![2_000_001, 0x011, 3_000_001], vec![]),
            ctx,
            None,
        )
        .unwrap();
    for slot in [6, 7, 8] {
        assert_eq!(
            world
                .translate_display_text(&format!("\\s[{slot}]"), ctx, None)
                .unwrap(),
            "一",
            "S[{slot}] must preserve translated marker across indirect/literal copy"
        );
    }

    // 3) Progressive typewriter accumulator: S[5] += pop_char + neutral "\n" + "\c[0]"
    world
        .execute_string_command(
            &cmd122(vec![3_000_005, 0x101, 3_000_001], vec![]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(
        world.translate_display_text("\\s[5]", ctx, None).unwrap(),
        "一"
    );
    world
        .execute_string_command(&cmd122(vec![3_000_005, 0x100], vec!["\n\\c[0]"]), ctx, None)
        .unwrap();
    assert_eq!(
        world.translate_display_text("\\s[5]", ctx, None).unwrap(),
        "一\n\\c[0]"
    );

    // 4) Mixed append & fresh overwrite safety:
    //    - Untranslated "名前：" + translated "一" must NOT freeze marker
    world
        .execute_string_command(&cmd122(vec![3_000_010, 0x000], vec!["名前："]), ctx, None)
        .unwrap();
    world
        .execute_string_command(
            &cmd122(vec![3_000_010, 0x101, 3_000_001], vec![]),
            ctx,
            None,
        )
        .unwrap();
    assert!(!world.is_string_var_translated(StringVarAddress::Global(10)));
    //    - Translated "一" + untranslated "攻撃" clears marker
    world
        .execute_string_command(&cmd122(vec![3_000_002, 0x100], vec!["攻撃"]), ctx, None)
        .unwrap();
    assert!(!world.is_string_var_translated(StringVarAddress::Global(2)));
    //    - Fresh overwrite with untranslated literal "一" clears marker so it DOES translate to "壹"
    world
        .execute_string_command(&cmd122(vec![3_000_006, 0x000], vec!["一"]), ctx, None)
        .unwrap();
    assert_eq!(
        world.translate_display_text("\\s[6]", ctx, None).unwrap(),
        "壹"
    );
}

#[test]
fn issue_144_ce_string_arg_and_return_preserve_translated_marker() {
    let hook = Arc::new(
        TextHook::parse(&encode_rthk(
            TEXT_HOOK_FLAG_FONT_PRIORITY,
            &[],
            &[],
            &[("一歩前", "一步向前"), ("一", "壹")],
        ))
        .unwrap(),
    );
    let mut world = WorldState::default();
    world.set_text_hook(Some(hook));

    // CE#1 echoes its cself[5] string arg into S[20] via op=101-equivalent check & returns cself[5]
    let mut lib = ProgramLibrary::new();
    lib.register_common_event(&make_common_event(
        1,
        "EchoChar",
        vec![raw_cmd_op(122, vec![1_600_006, 0x001, 1_600_005], vec![])],
        Some(1_600_006),
    ));
    // Caller CE#2: S[0] = "一歩前"; S[1] = pop_char(S[0]); call CE#1(S[1]) -> S[9]; call CE#1("\s[1]") -> S[10]
    lib.register_common_event(&make_common_event(
        2,
        "Caller",
        vec![
            cmd122(vec![3_000_000, 0], vec!["一歩前"]),
            cmd122(vec![3_000_001, 0x401, 3_000_000], vec![]),
            raw_cmd_op(
                210,
                vec![500_001, 0x0100_0010, 3_000_001, 3_000_009],
                vec![],
            ),
            raw_cmd_op(
                210,
                vec![500_001, 0x0100_1010, 3_000_010],
                vec!["", "\\s[1]"],
            ),
        ],
        None,
    ));

    let mut vm = Vm::new(VmConfig::default());
    vm.spawn(
        FiberKind::Main,
        ProgramId::Common(2),
        VarContext {
            common_event: Some(2),
            ..Default::default()
        },
        &lib,
    )
    .unwrap();
    let mut subs = VmSubsystems::default();
    vm.tick(&lib, &mut world, &InputState::default(), &mut subs)
        .unwrap();

    let ctx = VarContext::default();
    assert_eq!(
        world.translate_display_text("\\s[9]", ctx, None).unwrap(),
        "一"
    );
    assert_eq!(
        world.translate_display_text("\\s[10]", ctx, None).unwrap(),
        "一"
    );
}

#[test]
fn issue_145_literal_and_indirect_var_sources_pretranslate_before_slice() {
    let hook = Arc::new(
        TextHook::parse(&encode_rthk(
            TEXT_HOOK_FLAG_FONT_PRIORITY,
            &[],
            &[],
            &[
                ("前に一歩", "向前一步"),
                ("一歩前", "一步向前"),
                ("行A\n行B", "第A行\n第B行"),
                ("一", "壹"),
            ],
        ))
        .unwrap(),
    );
    let mut world = WorldState::default();
    world.set_text_hook(Some(hook));
    let ctx = VarContext::default();

    // 1) Literal source into 0x400: "前に一歩" -> first char "向" (and "一歩前" -> "一", not "壹"!)
    world
        .execute_string_command(&cmd122(vec![3_000_001, 0x400], vec!["前に一歩"]), ctx, None)
        .unwrap();
    assert_eq!(
        world.read_string(StringVarAddress::Global(1)).unwrap(),
        "向"
    );
    world
        .execute_string_command(&cmd122(vec![3_000_002, 0x400], vec!["一歩前"]), ctx, None)
        .unwrap();
    assert_eq!(
        world.translate_display_text("\\s[2]", ctx, None).unwrap(),
        "一"
    );

    // 2) Literal source into 0x300 & 0x200 (multi-line)
    world
        .execute_string_command(&cmd122(vec![3_000_003, 0x300], vec!["行A\n行B"]), ctx, None)
        .unwrap();
    assert_eq!(
        world.read_string(StringVarAddress::Global(3)).unwrap(),
        "第A行"
    );
    world
        .execute_string_command(&cmd122(vec![3_000_004, 0x200], vec!["行A\n行B"]), ctx, None)
        .unwrap();
    assert_eq!(
        world.read_string(StringVarAddress::Global(4)).unwrap(),
        "第A行"
    );

    // 3) Indirect string-variable pointer source (0x402 & 0x302): consumes *V[0] cleanly!
    world
        .execute_string_command(&cmd122(vec![3_000_010, 0x000], vec!["前に一歩"]), ctx, None)
        .unwrap();
    world
        .write_number(VarAddress::Global(0), 3_000_010, ctx)
        .unwrap();
    let mut indirect_chars = String::new();
    loop {
        world
            .execute_string_command(
                &cmd122(vec![3_000_011, 0x402, 2_000_000], vec![]),
                ctx,
                None,
            )
            .unwrap();
        let ch = world.read_string(StringVarAddress::Global(11)).unwrap();
        if ch.is_empty() {
            break;
        }
        indirect_chars.push_str(&world.translate_display_text("\\s[11]", ctx, None).unwrap());
    }
    assert_eq!(indirect_chars, "向前一步");

    world
        .execute_string_command(&cmd122(vec![3_000_012, 0x000], vec!["行A\n行B"]), ctx, None)
        .unwrap();
    world
        .write_number(VarAddress::Global(1), 3_000_012, ctx)
        .unwrap();
    world
        .execute_string_command(
            &cmd122(vec![3_000_013, 0x302, 2_000_001], vec![]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(
        world.read_string(StringVarAddress::Global(13)).unwrap(),
        "第A行"
    );
    world
        .execute_string_command(
            &cmd122(vec![3_000_013, 0x302, 2_000_001], vec![]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(
        world.read_string(StringVarAddress::Global(13)).unwrap(),
        "第B行"
    );
}

#[test]
fn issue_145_db_sources_pretranslate_readonly_and_preserve_path_isolation() {
    let hook = Arc::new(
        TextHook::parse(&encode_rthk(
            TEXT_HOOK_FLAG_FONT_PRIORITY,
            &[],
            &[],
            &[
                ("前に一歩", "向前一步"),
                ("行A\n行B", "第A行\n第B行"),
                ("攻撃", "攻击"),
                ("氷結", "冰结"),
                ("Picture/bg.png", "不要翻译图片"),
                ("Data/save.sav", "不要翻译存档"),
            ],
        ))
        .unwrap(),
    );
    let mut world = WorldState::default();
    world.set_text_hook(Some(hook));
    setup_test_text_db(
        &mut world,
        DatabaseKind::User,
        &[
            "前に一歩",
            "行A\n行B",
            "Picture/bg.png",
            "氷結",
            "攻撃\n氷結",
        ],
    );
    let ctx = VarContext::default();

    // Direct DB-read source (0x401/0x301 with UDB address 1_000_000_000+field) AND indirect DB (0x402):
    //    translates in memory while NEVER mutating the UDB cell!
    let udb_f0 = 1_000_000_000;
    let udb_f1 = 1_000_000_001;
    let udb_path = 1_000_000_002;
    let udb_key = 1_000_000_003;
    let udb_list = 1_000_000_004;
    world
        .execute_string_command(&cmd122(vec![3_000_020, 0x401, udb_f0], vec![]), ctx, None)
        .unwrap();
    assert_eq!(
        world.read_string(StringVarAddress::Global(20)).unwrap(),
        "向"
    );
    world
        .write_number(VarAddress::Global(2), udb_f0, ctx)
        .unwrap();
    world
        .execute_string_command(
            &cmd122(vec![3_000_021, 0x402, 2_000_002], vec![]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(
        world.read_string(StringVarAddress::Global(21)).unwrap(),
        "向"
    );
    world
        .execute_string_command(&cmd122(vec![3_000_022, 0x301, udb_f1], vec![]), ctx, None)
        .unwrap();
    assert_eq!(
        world.read_string(StringVarAddress::Global(22)).unwrap(),
        "第A行"
    );
    // Verify UDB cells remain 100% untouched!
    assert_eq!(
        world
            .databases
            .read_text(DatabaseAddress::decode(udb_f0).unwrap())
            .unwrap(),
        "前に一歩"
    );
    assert_eq!(
        world
            .databases
            .read_text(DatabaseAddress::decode(udb_f1).unwrap())
            .unwrap(),
        "行A\n行B"
    );

    // 5) Path & DB-key isolation across literal, direct DB, and indirect DB sources!
    world
        .execute_string_command(
            &cmd122(vec![3_000_023, 0x400], vec!["Picture/bg.png"]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(
        world.read_string(StringVarAddress::Global(23)).unwrap(),
        "P"
    );
    world
        .execute_string_command(&cmd122(vec![3_000_024, 0x401, udb_path], vec![]), ctx, None)
        .unwrap();
    assert_eq!(
        world.read_string(StringVarAddress::Global(24)).unwrap(),
        "P"
    );
    world
        .execute_string_command(&cmd122(vec![3_000_025, 0x301, udb_key], vec![]), ctx, None)
        .unwrap();
    assert_eq!(
        world.read_string(StringVarAddress::Global(25)).unwrap(),
        "氷結"
    );
    world
        .execute_string_command(&cmd122(vec![3_000_026, 0x301, udb_list], vec![]), ctx, None)
        .unwrap();
    assert_eq!(
        world.read_string(StringVarAddress::Global(26)).unwrap(),
        "攻撃"
    );
}

#[test]
fn review_fixes_neutral_prefix_control_tokens_nested_expansion_and_peek_consistency() {
    let hook = Arc::new(
        TextHook::parse(&encode_rthk(
            TEXT_HOOK_FLAG_FONT_PRIORITY,
            &[],
            &[],
            &[
                ("一歩前", "一步向前"),
                ("一", "壹"),
                ("冒険者", "冒险者"),
                ("こんにちは\\s[9]", "你好\\s[9]"),
                ("第\\v[0]章", "第\\v[0]章译"),
                ("行A\n行B", "第A行\n第B行"),
            ],
        ))
        .unwrap(),
    );
    let mut world = WorldState::default();
    world.set_text_hook(Some(hook));
    let ctx = VarContext::default();

    // Slice "一歩前" -> S[1] = "一" (translated marker set).
    world
        .execute_string_command(&cmd122(vec![3_000_000, 0], vec!["一歩前"]), ctx, None)
        .unwrap();
    world
        .execute_string_command(
            &cmd122(vec![3_000_001, 0x401, 3_000_000], vec![]),
            ctx,
            None,
        )
        .unwrap();

    // Finding 1: 0x100 append onto non-empty neutral prefixes ("\f[18]", "\c[1]", "「", "  ", "\img[icon.png]")
    for (idx, prefix) in [
        (2, "\\f[18]"),
        (3, "\\c[1]"),
        (4, "「"),
        (5, "  "),
        (6, "\\img[icon.png]"),
    ] {
        let addr = 3_000_000 + idx;
        world
            .execute_string_command(&cmd122(vec![addr, 0x000], vec![prefix]), ctx, None)
            .unwrap();
        world
            .execute_string_command(&cmd122(vec![addr, 0x101, 3_000_001], vec![]), ctx, None)
            .unwrap();
        assert_eq!(
            world
                .translate_display_text(&format!("\\s[{idx}]"), ctx, None)
                .unwrap(),
            format!("{prefix}一"),
            "neutral prefix {prefix:?} + translated char must not double-translate"
        );
    }

    // Finding 2a: \\n, \\\\, \img[icon.png], \imgS[ui/badge.png], \cE[1] stay neutral in 0x100 & 0x000
    world
        .execute_string_command(
            &cmd122(vec![3_000_007, 0x001, 3_000_001], vec![]),
            ctx,
            None,
        )
        .unwrap();
    world
        .execute_string_command(
            &cmd122(
                vec![3_000_007, 0x100],
                vec!["\\n\\\\\\imgS[ui/badge.png]\\cE[1]"],
            ),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(
        world.translate_display_text("\\s[7]", ctx, None).unwrap(),
        "一\\n\\\\\\imgS[ui/badge.png]\\cE[1]"
    );
    world
        .execute_string_command(
            &cmd122(vec![3_000_008, 0x000], vec!["\\img[icon.png]\\s[1]\\n"]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(
        world.translate_display_text("\\s[8]", ctx, None).unwrap(),
        "\\img[icon.png]一\\n"
    );

    // Finding 2b: translated var containing nested UNTRANSLATED \s[9] ("冒険者") must NOT mark
    // copied destination as fully translated; nested neutral numeric \v[0] DOES preserve marker.
    world
        .execute_string_command(&cmd122(vec![3_000_009, 0x000], vec!["冒険者"]), ctx, None)
        .unwrap();
    world
        .write_string(StringVarAddress::Global(11), "你好\\s[9]".to_owned())
        .unwrap();
    world.mark_string_var_translated(StringVarAddress::Global(11));
    world
        .execute_string_command(&cmd122(vec![3_000_012, 0x000], vec!["\\s[11]"]), ctx, None)
        .unwrap();
    assert!(!world.is_string_var_translated(StringVarAddress::Global(12)));

    world.write_number(VarAddress::Global(0), 5, ctx).unwrap();
    world
        .write_string(StringVarAddress::Global(13), "第\\v[0]章".to_owned())
        .unwrap();
    world.mark_string_var_translated(StringVarAddress::Global(13));
    world
        .execute_string_command(&cmd122(vec![3_000_014, 0x000], vec!["\\s[13]"]), ctx, None)
        .unwrap();
    assert!(world.is_string_var_translated(StringVarAddress::Global(14)));

    // Finding 3: 0x201 peek respects active_slice_vars so peek + 0x301 consume never diverge on
    // an unmatched multi-line suffix ("X\n行A\n行B" -> after consuming "X", suffix "行A\n行B" stays raw).
    world
        .execute_string_command(
            &cmd122(vec![3_000_015, 0x000], vec!["X\n行A\n行B"]),
            ctx,
            None,
        )
        .unwrap();
    world
        .execute_string_command(
            &cmd122(vec![3_000_016, 0x301, 3_000_015], vec![]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(
        world.read_string(StringVarAddress::Global(16)).unwrap(),
        "X"
    );
    world
        .execute_string_command(
            &cmd122(vec![3_000_017, 0x201, 3_000_015], vec![]),
            ctx,
            None,
        )
        .unwrap();
    world
        .execute_string_command(
            &cmd122(vec![3_000_018, 0x301, 3_000_015], vec![]),
            ctx,
            None,
        )
        .unwrap();
    assert_eq!(
        world.read_string(StringVarAddress::Global(17)).unwrap(),
        "行A"
    );
    assert_eq!(
        world.read_string(StringVarAddress::Global(18)).unwrap(),
        "行A"
    );
}
