use std::sync::Arc;

use super::{TEXT_HOOK_FLAG_FONT_PRIORITY, TEXT_HOOK_MAGIC, TEXT_HOOK_VERSION, TextHook};
use crate::arithmetic::StringVarAddress;
use crate::world::{VarContext, WorldState};
use wolf_data::{RawCommand, Span, TextEncoding, WolfString};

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
