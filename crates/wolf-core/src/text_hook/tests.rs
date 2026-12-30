use std::sync::Arc;

use super::*;
use crate::arithmetic::{DatabaseAddress, DatabaseKind};
use crate::host::{AssetHost, ExecutionMode, HostError, InputState, SaveStore};
use crate::native_sav::import_tests::{TestAssets, setup_two_map_engine};
use crate::native_sav::{NativeSavExportOptions, export_snapshot_to_native_sav};
use crate::picture::{
    NativeImagePicRestore, NativePicCommon, NativeTextPicRestore, PictureManager,
};
use crate::rich_text::{
    LayoutOptions, TextReveal, expand_window_title_with_hook, layout_rich_text,
};
use crate::save::SaveSlotRef;
use crate::vm::{ProgramId, ProgramLibrary, Vm, VmConfig, VmSubsystems};
use crate::world::{VarContext, WorldState};
use wolf_data::{
    Database, DatabaseProject, DatabaseProjectField, DatabaseProjectType, DatabaseRow,
    DatabaseType, RawCommand, Span, TextEncoding, WolfString,
};

fn build_rthk(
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
        for &(k, v) in section {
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

fn raw_cmd(opcode: u32, indent: u8, args: &[i32], strings: &[&str]) -> RawCommand {
    RawCommand {
        span: Span::new(0, 0),
        opcode,
        indent,
        args: args.to_vec(),
        strings: strings.iter().map(|s| ws(s)).collect(),
        terminator: 0,
        movement: None,
        extension: None,
    }
}

struct StubAssetHost {
    files: HashMap<String, Vec<u8>>,
}

impl StubAssetHost {
    fn new() -> Self {
        Self {
            files: HashMap::new(),
        }
    }
}

impl AssetHost for StubAssetHost {
    fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
        self.files
            .get(path)
            .cloned()
            .ok_or_else(|| HostError::NotFound(path.to_owned()))
    }

    fn exists(&self, path: &str) -> bool {
        self.files.contains_key(path)
    }

    fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
        if self.files.contains_key(path) {
            Ok([64, 64])
        } else {
            Err(HostError::NotFound(path.to_owned()))
        }
    }
}

fn make_single_string_db(
    type_name: &str,
    row_name: &str,
    field_name: &str,
    cell_value: &str,
) -> (Database, DatabaseProject) {
    let db = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![DatabaseType {
            span: Span::new(0, 0),
            tag: 100_000,
            extra: None,
            fields: vec![2000],
            rows: vec![DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![],
                strings: vec![ws(cell_value)],
            }],
        }],
        terminator: 0xC4,
    };
    let proj = DatabaseProject {
        types: vec![DatabaseProjectType {
            span: Span::new(0, 0),
            name: ws(type_name),
            description: ws(""),
            fields: vec![DatabaseProjectField {
                name: ws(field_name),
                field_type: 1,
                memo: ws(""),
                string_args: vec![],
                int_args: vec![],
                default_value: 0,
            }],
            row_names: vec![ws(row_name)],
            raw_field_type_list_size: 1,
        }],
    };
    (db, proj)
}

#[test]
fn parse_rthk_valid_and_malformed_payloads() {
    let valid = build_rthk(
        TEXT_HOOK_FLAG_FONT_PRIORITY,
        &[("アリス", "爱丽丝")],
        &[("Map001.mps\0ev1_p0_pc0", "你好，勇者！")],
        &[("こんにちは", "你好")],
    );
    let hook = TextHook::parse(&valid).expect("valid RTXTTHK1 must parse");
    assert!(hook.is_active());
    assert!(hook.font_priority());
    assert!(hook.has_scoped_ids());
    assert_eq!(hook.speakers_len(), 1);
    assert_eq!(hook.by_id_len(), 1);
    assert_eq!(hook.by_text_len(), 1);

    // Flags = 0 disables font_priority; empty sections mean inactive.
    let empty_hook = TextHook::parse(&build_rthk(0, &[], &[], &[])).unwrap();
    assert!(!empty_hook.is_active());
    assert!(!empty_hook.font_priority());

    // Too short (< 28 bytes)
    assert!(TextHook::parse(&valid[..16]).is_err());
    assert!(TextHook::parse(&[]).is_err());

    // Bad magic
    let mut bad_magic = valid.clone();
    bad_magic[0] = b'X';
    assert!(TextHook::parse(&bad_magic).is_err());

    // Unsupported version
    let mut bad_ver = valid.clone();
    bad_ver[8..12].copy_from_slice(&2u32.to_le_bytes());
    assert!(TextHook::parse(&bad_ver).is_err());

    // Trailing garbage bytes
    let mut trailing = valid.clone();
    trailing.push(0x00);
    assert!(TextHook::parse(&trailing).is_err());

    // Truncated body
    assert!(TextHook::parse(&valid[..valid.len() - 1]).is_err());

    // Invalid UTF-8 in value
    let mut bad_utf8 = build_rthk(0, &[], &[], &[("abc", "xyz")]);
    let last = bad_utf8.len() - 1;
    bad_utf8[last] = 0xFF;
    assert!(TextHook::parse(&bad_utf8).is_err());

    // Excessive section entry count
    let mut huge_count = build_rthk(0, &[], &[], &[]);
    huge_count[16..20].copy_from_slice(&(MAX_SECTION_ENTRIES as u32 + 1).to_le_bytes());
    assert!(TextHook::parse(&huge_count).is_err());

    // Excessive string byte length (> 1 MiB)
    let mut huge_str = build_rthk(0, &[("a", "b")], &[], &[]);
    huge_str[20..24].copy_from_slice(&(MAX_STRING_BYTES as u32 + 1).to_le_bytes());
    assert!(TextHook::parse(&huge_str).is_err());
}

#[test]
fn scoped_by_id_rejects_json_and_bare_keys_and_handles_ambiguous_basenames() {
    let bytes = build_rthk(
        0,
        &[],
        &[
            ("1", "bare_should_be_ignored"),
            ("dictionary.json\u{0}1", "json_should_be_ignored"),
            ("Data/Map001.JSON\0ev1_p0_pc0", "upper_json_ignored"),
            ("MapData/Map001.mps\0ev1_p0_pc0", "地图一对话"),
            ("AreaA/Shared.mps\0ev0_p0_pc0", "区域A对话"),
            ("AreaB/Shared.mps\0ev0_p0_pc0", "区域B对话"),
        ],
        &[("挨拶", "问候")],
    );
    let hook = TextHook::parse(&bytes).unwrap();

    // `.json` paths must NEVER match.
    assert_eq!(hook.resolve_scoped_by_id("dictionary.json", "1"), None);
    assert_eq!(
        hook.resolve_scoped_by_id("Data/Map001.JSON", "ev1_p0_pc0"),
        None
    );

    // Valid scoped path matches exact, case-insensitive, and unambiguous basename.
    assert_eq!(
        hook.resolve_scoped_by_id("MapData/Map001.mps", "ev1_p0_pc0"),
        Some("地图一对话")
    );
    assert_eq!(
        hook.resolve_scoped_by_id("./mapdata\\map001.mps", "EV1_P0_PC0"),
        Some("地图一对话")
    );
    assert_eq!(
        hook.resolve_scoped_by_id("Map001.mps", "ev1_p0_pc0"),
        Some("地图一对话")
    );

    // Ambiguous basename across AreaA & AreaB must NOT match bare basename, only full paths.
    assert_eq!(hook.resolve_scoped_by_id("Shared.mps", "ev0_p0_pc0"), None);
    assert_eq!(
        hook.resolve_scoped_by_id("AreaA/Shared.mps", "ev0_p0_pc0"),
        Some("区域A对话")
    );
    assert_eq!(
        hook.resolve_scoped_by_id("AreaB/Shared.mps", "ev0_p0_pc0"),
        Some("区域B对话")
    );
}

#[test]
fn lookup_hierarchy_ruby_controls_speaker_multiline_rare_cjk_and_double_translation_guard() {
    let bytes = build_rthk(
        TEXT_HOOK_FLAG_FONT_PRIORITY,
        &[("アリス", "爱丽丝")],
        &[],
        &[
            ("こんにちは", "你好"),
            ("赤い文字", "红色文字"),
            ("ポーション", "药水"),
            ("回復薬", "回复药"),
            ("ニューゲーム", "新游戏"),
            ("これは漢字です", "这是汉字"),
            ("我が輩", "吾辈"),
            ("『まよろば』", "『真夜罗场』"),
            ("剣", "剑"),
            ("剑", "DOUBLE_TRANSLATION_BUG"),
            ("一行目", "第一行"),
            ("二行目", "第二行"),
            (
                "レア文字テスト",
                "HP恢复50% (Potion+1) / Quest目标 「『【门广复鬱齉𠮷】』」……——",
            ),
        ],
    );
    let hook = TextHook::parse(&bytes).unwrap();

    // 1. Exact & trimmed preserving leading/trailing whitespace
    assert_eq!(hook.resolve_text("こんにちは").as_deref(), Some("你好"));
    assert_eq!(
        hook.resolve_text("  \nこんにちは\t ").as_deref(),
        Some("  \n你好\t ")
    );

    // 2. Speaker prefix standalone and `【speaker】body`
    assert_eq!(
        hook.resolve_text("【アリス】").as_deref(),
        Some("【爱丽丝】")
    );
    assert_eq!(
        hook.resolve_text("【アリス】\nこんにちは").as_deref(),
        Some("【爱丽丝】\n你好")
    );

    // 3. `\r[base,ruby]` ruby-stripped fallback (including multi-ruby & escaped `\\r[...]`)
    assert_eq!(
        hook.resolve_text(r"これは\r[漢字,かんじ]です").as_deref(),
        Some("这是汉字")
    );
    assert_eq!(
        hook.resolve_text(r"\r[我,わ]が\r[輩,はい]").as_deref(),
        Some("吾辈")
    );
    assert_eq!(
        hook.resolve_text(r"\sp[60]『まよろば』").as_deref(),
        Some(r"\sp[60]『真夜罗场』")
    );
    assert_eq!(strip_wolf_ruby_tags(r"\\r[漢字,かんじ]"), None);

    // 4. WOLF control-code segmented fallback preserving `\c`, `\i`, `\img`, `<C>`
    assert_eq!(
        hook.resolve_text(r"\c[1]赤い文字\c[0]").as_deref(),
        Some(r"\c[1]红色文字\c[0]")
    );
    assert_eq!(
        hook.resolve_text(r"\i[5]ポーション").as_deref(),
        Some(r"\i[5]药水")
    );
    assert_eq!(
        hook.resolve_text(r"\img[Picture/\s[0].png]回復薬")
            .as_deref(),
        Some(r"\img[Picture/\s[0].png]回复药")
    );
    assert_eq!(
        hook.resolve_text("<C>ニューゲーム").as_deref(),
        Some("<C>新游戏")
    );
    assert_eq!(
        hook.resolve_text(r"\c[1]これは\r[漢字,かんじ]です\c[0]")
            .as_deref(),
        Some(r"\c[1]这是汉字\c[0]")
    );

    // 5. Multi-line per-line fallback
    assert_eq!(
        hook.resolve_text("一行目\n二行目").as_deref(),
        Some("第一行\n第二行")
    );

    // 6. Double-translation idempotency guard (`translated_values`)
    assert_eq!(hook.resolve_text("剣").as_deref(), Some("剑"));
    assert_eq!(
        hook.resolve_text("剑"),
        None,
        "already-translated target value must never double-translate"
    );
    assert_eq!(hook.resolve_text("  剑  "), None);
    assert_eq!(hook.resolve_text(r"\c[1]剑\c[0]"), None);

    // 7. Mixed CJK/English + rare/SMP CJK (`𠮷`, `鬱`, `齉`, `门`, `复`)
    assert_eq!(
        hook.resolve_text("レア文字テスト").as_deref(),
        Some("HP恢复50% (Potion+1) / Quest目标 「『【门广复鬱齉𠮷】』」……——")
    );
}

#[test]
fn multiline_with_inline_controls_prefers_per_line_before_cross_line_segmentation() {
    let bytes = build_rthk(
        0,
        &[],
        &[],
        &[
            ("普通の行", "普通的一行"),
            ("二行目の会話", "第二行对话"),
            (
                r"もう行こう、\c[1]\cself[5]\c[0]！",
                r"我们走吧，\c[1]\cself[5]\c[0]！",
            ),
            ("複数行A\n複数行B", "跨行译文A\n跨行译文B"),
        ],
    );
    let hook = TextHook::parse(&bytes).unwrap();

    // Multi-line message where one line is an exact inline-escape entry must translate ALL lines
    // rather than short-circuiting via cross-line control segmentation.
    assert_eq!(
        hook.resolve_text("普通の行\n二行目の会話\nもう行こう、\\c[1]\\cself[5]\\c[0]！")
            .as_deref(),
        Some("普通的一行\n第二行对话\n我们走吧，\\c[1]\\cself[5]\\c[0]！")
    );

    // Leading display control on line 1 + exact inline-escape entry on line 2 both translate.
    assert_eq!(
        hook.resolve_text("\\sp[60]普通の行\nもう行こう、\\c[1]\\cself[5]\\c[0]！")
            .as_deref(),
        Some("\\sp[60]普通的一行\n我们走吧，\\c[1]\\cself[5]\\c[0]！")
    );

    // Cross-line fallback still works when only a whole multi-line entry exists under a leading control.
    assert_eq!(
        hook.resolve_text("\\sp[60]複数行A\n複数行B").as_deref(),
        Some("\\sp[60]跨行译文A\n跨行译文B")
    );
}

#[test]
fn expand_text_for_display_protects_db_keys_and_asset_args_without_mutating_state() {
    let mut world = WorldState::new();
    let (cdb, cdb_proj) = make_single_string_db("KeyCfg", "決定", "キー", "Zキー");
    world
        .databases
        .load(DatabaseKind::Mutable, &cdb, Some(&cdb_proj))
        .unwrap();

    let (udb, udb_proj) = make_single_string_db("武器", "初期剣", "名前", "鉄の剣");
    world
        .databases
        .load(DatabaseKind::User, &udb, Some(&udb_proj))
        .unwrap();

    world.globals.set_string(0, "武器".into()).unwrap();
    world.globals.set_string(1, "決定".into()).unwrap();
    world.globals.set_string(2, "剣アイコン".into()).unwrap();
    world.commons.set_string(105, "初期剣".into()).unwrap(); // common 1, cself[5]
    world.globals.set_number(0, 1);

    let hook = Arc::new(
        TextHook::parse(&build_rthk(
            TEXT_HOOK_FLAG_FONT_PRIORITY,
            &[],
            &[],
            &[
                ("KeyCfg", "键位配置"),
                ("決定", "确定"),
                ("Zキー", "Z键"),
                ("武器", "兵器"),
                ("初期剣", "初始之剑"),
                ("鉄の剣", "铁剑"),
                ("剣アイコン", "剑图标"),
            ],
        ))
        .unwrap(),
    );
    world.set_text_hook(Some(hook));

    let ctx = VarContext {
        map_id: Some(0),
        event_id: Some(0),
        common_event: Some(1),
    };

    // 1. Named DB lookup `\cdb[KeyCfg:決定:0]` and nested `\cdb[KeyCfg:\s[1]:0]` MUST NOT translate lookup keys!
    assert_eq!(
        world
            .expand_text_for_display(r"\cdb[KeyCfg:決定:0]", ctx)
            .unwrap(),
        "Z键"
    );
    assert_eq!(
        world
            .expand_text_for_display(r"\cdb[KeyCfg:\s[1]:0]", ctx)
            .unwrap(),
        "Z键"
    );

    // 2. Nested `\udb[\s[0]:\cself[5]:0]` MUST expand `\s[0]` & `\cself[5]` untranslated for lookup,
    //    and translate ONLY the top-level emitted display value `"鉄の剣"` -> `"铁剑"`.
    assert_eq!(
        world
            .expand_text_for_display(r"\udb[\s[0]:\cself[5]:0]", ctx)
            .unwrap(),
        "铁剑"
    );

    // 3. `\img[...]`, `\imgS[...]`, and `\font[...]` arguments MUST stay untranslated while
    //    adjacent display text translates cleanly!
    assert_eq!(
        world
            .expand_text_for_display(
                r"\font[\v[0]]\img[Picture/\s[2].png]\imgS[Icon/\cself[5].png]\s[2]",
                ctx
            )
            .unwrap(),
        r"\font[1]\img[Picture/剣アイコン.png]\imgS[Icon/初期剣.png]剑图标"
    );

    // 4. Non-display `expand_text` and underlying world DB/variables are 100% UNMUTATED!
    assert_eq!(world.globals.string(0), "武器");
    assert_eq!(world.globals.string(1), "決定");
    assert_eq!(world.commons.string(105), "初期剣");
    assert_eq!(
        world
            .databases
            .read_text(DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 0,
                row: 0,
                field: 0,
            })
            .unwrap(),
        "Zキー"
    );
    assert_eq!(
        world.expand_text(r"\cdb[KeyCfg:\s[1]:0]", ctx).unwrap(),
        "Zキー"
    );
}

#[test]
fn opcode_101_face_prefix_ruby_syss26_27_ordering_and_scoped_by_id() {
    let mut world = WorldState::new();
    world.systems.set_string(26, r"\f[20]".into()).unwrap();
    world.systems.set_string(27, r"\c[0]".into()).unwrap();
    world.globals.set_string(0, "勇者".into()).unwrap();

    let hook = Arc::new(
        TextHook::parse(&build_rthk(
            TEXT_HOOK_FLAG_FONT_PRIORITY,
            &[("アリス", "爱丽丝")],
            &[
                ("Map001.mps\0ev2_p0_pc0", r"特定台词：\s[0]"),
                ("dictionary.json\0ev2_p0_pc1", "MUST_NOT_MATCH_JSON"),
            ],
            &[
                ("こんにちは漢字", "你好汉字"),
                ("勇者", "勇者CN"),
                ("特定前の文", "通用译文"),
            ],
        ))
        .unwrap(),
    );
    world.set_text_hook(Some(hook));

    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::MapPage {
        map_id: 1,
        event_id: 2,
        page_index: 0,
    };
    lib.register_program(
        prog.clone(),
        "map1",
        vec![
            raw_cmd(101, 0, &[], &["@5\n特定前の文"]),
            raw_cmd(101, 0, &[], &["@1\nこんにちは\\r[漢字,かんじ]"]),
        ],
    );

    let mut vm = Vm::new(VmConfig {
        execution_mode: ExecutionMode::Compat,
        ..VmConfig::default()
    });
    let ctx = VarContext {
        map_id: Some(1),
        event_id: Some(2),
        common_event: None,
    };
    vm.spawn_main_if_idle(prog, ctx, &lib).unwrap();

    // Tick 1: pc=0 matches scoped `by_id` ("Map001.mps\0ev2_p0_pc0"), strips `@5\n` -> Sys[0]=5,
    // expands `\s[0]` -> "勇者CN", and wraps SysS[26]/SysS[27] LAST!
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();
    assert_eq!(world.systems.number(0), 5);
    assert_eq!(world.systems.string(25), r"\f[20]特定台词：勇者CN\c[0]");
    assert_eq!(
        vm.active_message().unwrap().expanded_text,
        r"\f[20]特定台词：勇者CN\c[0]"
    );

    // Dismiss message 1 so pc=1 executes (`@1\nこんにちは\r[漢字,かんじ]`).
    let mut confirm = InputState::default();
    confirm.logical.buttons = 0x01;
    for _ in 0..4 {
        vm.tick(&lib, &mut world, &confirm, &mut VmSubsystems::default())
            .unwrap();
        vm.tick(
            &lib,
            &mut world,
            &InputState::default(),
            &mut VmSubsystems::default(),
        )
        .unwrap();
        if world.systems.number(0) == 1 {
            break;
        }
    }
    assert_eq!(world.systems.number(0), 1);
    assert_eq!(world.systems.string(25), r"\f[20]你好汉字\c[0]");
    // Verify original variable `s[0]` was never mutated.
    assert_eq!(world.globals.string(0), "勇者");
}

#[test]
fn opcode_102_choices_translate_ui_and_syss40_49_preserving_empty_hidden_slots() {
    let mut world = WorldState::new();
    world.globals.set_string(0, "つづきから".into()).unwrap();
    world.globals.set_string(1, "".into()).unwrap();

    let hook = Arc::new(
        TextHook::parse(&build_rthk(
            0,
            &[],
            &[("CommonEvent.dat\0ce3_pc0_opt0", "开始新冒险")],
            &[("はじめから", "从头开始"), ("つづきから", "继续游戏")],
        ))
        .unwrap(),
    );
    world.set_text_hook(Some(hook));

    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Common(3);
    lib.register_program(
        prog.clone(),
        "ce3",
        vec![
            raw_cmd(102, 0, &[0x13], &["はじめから", r"\s[0]", r"\s[1]"]),
            raw_cmd(401, 0, &[1], &[]),
            raw_cmd(401, 0, &[2], &[]),
            raw_cmd(401, 0, &[3], &[]),
            raw_cmd(499, 0, &[], &[]),
        ],
    );

    let mut vm = Vm::new(VmConfig::default());
    let ctx = VarContext {
        common_event: Some(3),
        ..VarContext::default()
    };
    vm.spawn_main_if_idle(prog, ctx, &lib).unwrap();
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems::default(),
    )
    .unwrap();

    let choice = vm.active_choice().expect("active choice state");
    // Empty 3rd option (`\s[1] == ""`) remains hidden!
    assert_eq!(choice.options, vec!["开始新冒险", "继续游戏"]);
    // `SysS[40..=49]` also receives translated labels for custom parallel choice renderers.
    assert_eq!(world.systems.string(40), "开始新冒险");
    assert_eq!(world.systems.string(41), "继续游戏");
    assert_eq!(world.systems.string(42), "");
    // Source string variable `s[0]` remains untranslated.
    assert_eq!(world.globals.string(0), "つづきから");
}

#[test]
fn opcode_150_variant_2_translates_text_while_variant_0_and_1_never_translate_paths() {
    let mut world = WorldState::new();
    world
        .globals
        .set_string(0, "Picture/剣.png".into())
        .unwrap();
    world.globals.set_string(1, "ポーション".into()).unwrap();

    let hook = Arc::new(
        TextHook::parse(&build_rthk(
            0,
            &[],
            &[],
            &[
                ("Picture/剣.png", "Picture/BROKEN_TRANSLATED.png"),
                ("ポーション", "回复药水"),
                ("獲得:", "获得:"),
            ],
        ))
        .unwrap(),
    );
    world.set_text_hook(Some(hook));

    let mut assets = StubAssetHost::new();
    assets.files.insert("Picture/剣.png".into(), vec![0u8; 16]);

    let mut pictures = PictureManager::new(640, 480).unwrap();
    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Common(10);

    // 1) op=150 flags=0x00 (op=0, variant=0: literal image path) -> pic 1
    // 2) op=150 flags=0x10 (op=0, variant=1: string-var image path `s[0] = 3_000_000`) -> pic 2
    // 3) op=150 flags=0x20 (op=0, variant=2: text picture) -> pic 3
    let pic_args = |flags: i32, pic_id: i32, str_addr: i32| {
        vec![flags, pic_id, 0, 1, 1, 1, 255, 10, 10, 100, 0, str_addr]
    };
    lib.register_program(
        prog.clone(),
        "ce10",
        vec![
            raw_cmd(150, 0, &pic_args(0x00, 1, 0), &["Picture/剣.png"]),
            raw_cmd(150, 0, &pic_args(0x10, 2, 3_000_000), &[]),
            raw_cmd(150, 0, &pic_args(0x20, 3, 0), &[r"\c[1]獲得:\c[0]\s[1]"]),
        ],
    );

    let mut vm = Vm::new(VmConfig::default());
    let ctx = VarContext {
        common_event: Some(10),
        ..VarContext::default()
    };
    vm.spawn_main_if_idle(prog, ctx, &lib).unwrap();
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems {
            pictures: Some(&mut pictures),
            assets: Some(&mut assets),
            ..VmSubsystems::default()
        },
    )
    .unwrap();

    // Variant 0 and Variant 1 MUST load the original Japanese asset path `"Picture/剣.png"`.
    assert_eq!(
        pictures.picture_filename_for_query(1),
        Some("Picture/剣.png")
    );
    assert_eq!(
        pictures.picture_filename_for_query(2),
        Some("Picture/剣.png")
    );

    // Variant 2 text picture MUST render translated text (`獲得:` -> `获得:`, `\s[1]` -> `回复药水`).
    let scene = pictures.emit_render_scene(Vec::new()).unwrap();
    let text_overlay = scene
        .text_overlays
        .iter()
        .find(|ov| ov.picture_id == 3)
        .expect("variant 2 text overlay for pic 3");
    assert_eq!(text_overlay.text, "获得:回复药水");
}

#[test]
fn window_title_and_native_sav_text_picture_import_apply_read_only_translation() {
    // 1. Direct `expand_window_title_with_hook` test.
    let title_hook = TextHook::parse(&build_rthk(
        0,
        &[],
        &[],
        &[("魔女の家", "魔女之家"), ("完全版", "完整版")],
    ))
    .unwrap();
    let title = expand_window_title_with_hook(
        "<TITLE> - <TITLE_PLUS>",
        "魔女の家",
        "完全版",
        "WOLF",
        Some(&title_hook),
    )
    .unwrap();
    assert_eq!(title, "魔女之家 - 完整版");

    // 2. End-to-end native `.sav` export (untranslated Japanese game) -> load with active TextHook:
    //    text pictures re-layout with Chinese translation, image paths & variables stay untouched,
    //    and `WolfEngine::display_window_title()` translates read-only without mutating `game_identity`!
    let mut assets = TestAssets::new();
    assets.insert_image("Picture/bg.png", [64, 64]);
    let (mut engine, mut saves) = setup_two_map_engine(&mut assets);
    let orig_identity = engine.game_identity.clone();
    engine.world.globals.set_string(0, "元の値".into()).unwrap();

    let jp_pic_text = r"\f[22]\c[0]逃げないといけない気がする。";
    let layout = layout_rich_text(
        jp_pic_text,
        LayoutOptions::default(),
        &mut crate::host::ProportionalTextMetrics,
    )
    .unwrap();
    let mut reveal = TextReveal::from_layout_styled_with_shadow(
        &layout,
        0,
        &engine.world.text_color_palette(),
        0,
        0,
    );
    reveal.reveal_all();
    let make_common = || NativePicCommon {
        anchor: 0,
        blend: crate::render_scene::BlendMode::Normal,
        pos: [10, 20],
        opacity: 255,
        scale: [100, 100],
        rotation: 0,
        color: [100, 100, 100],
        map_relative: false,
        masked: false,
    };
    engine
        .pictures
        .restore_native_image_picture(NativeImagePicRestore {
            id: 1,
            path: "Picture/bg.png".into(),
            sheet_size: [64, 64],
            crop: None,
            div: [1, 1],
            pattern: 0,
            common: make_common(),
        });
    engine
        .pictures
        .restore_native_text_picture(NativeTextPicRestore {
            id: 2,
            source_text: jp_pic_text.into(),
            reveal,
            common: make_common(),
        });

    let orig_snap = engine.create_snapshot();
    let native_sav_bytes =
        export_snapshot_to_native_sav(&orig_snap, &NativeSavExportOptions::default()).unwrap();
    saves.write_slot(1, &native_sav_bytes).unwrap();

    // Now mount Chinese translation hook and load the old Japanese native save slot!
    let hook = Arc::new(
        TextHook::parse(&build_rthk(
            TEXT_HOOK_FLAG_FONT_PRIORITY,
            &[],
            &[],
            &[
                (orig_identity.as_str(), "汉化测试标题"),
                ("元の値", "不应修改变量"),
                ("逃げないといけない気がする。", "我感觉不得不逃了。"),
                ("Picture/bg.png", "Picture/BROKEN.png"),
            ],
        ))
        .unwrap(),
    );
    engine.set_text_hook(Some(hook));
    assert_eq!(engine.display_window_title(), "汉化测试标题");
    assert_eq!(engine.game_identity, orig_identity);
    assert_eq!(engine.world.systems.string(60), orig_identity);

    engine
        .load_from_save_slot_with_assets(&saves, &SaveSlotRef::Numbered(1), &mut assets)
        .unwrap();

    // Hook must survive save restoration!
    assert!(engine.world.text_hook().is_some());
    // Image picture path MUST stay untranslated.
    assert_eq!(
        engine.pictures.picture_filename_for_query(1),
        Some("Picture/bg.png")
    );
    // Text picture from old Japanese native `.sav` MUST render translated!
    let scene = engine.pictures.emit_render_scene(Vec::new()).unwrap();
    let text_ov = scene
        .text_overlays
        .iter()
        .find(|ov| ov.picture_id == 2)
        .expect("restored native text picture 2");
    assert_eq!(text_ov.text, "我感觉不得不逃了。");
    // Original string variable in restored world stays untouched.
    assert_eq!(engine.world.globals.string(0), "元の値");

    // Hook must also survive `reset_to_title`!
    engine.reset_to_title(&mut assets, &mut saves).unwrap();
    assert!(engine.world.text_hook().is_some());
    assert_eq!(engine.display_window_title(), "汉化测试标题");
}

#[test]
fn opcode_150_variant_2_handles_unexpanded_and_op122_pre_expanded_cself_templates() {
    let hook = Arc::new(
        TextHook::parse(&build_rthk(
            TEXT_HOOK_FLAG_FONT_PRIORITY,
            &[],
            &[],
            &[
                ("フェイネスト", "费内斯特"),
                (
                    "\\sp[\\cself[31]]ここは精霊達の力でつくられた\n精霊の国「\\cself[8]」",
                    "\\sp[\\cself[31]]这里是由精灵之力缔造的\n精灵之国「\\cself[8]」",
                ),
                (
                    "\\s[0]は\\v[1]ダメージを受けた！",
                    "受到了\\v[1]点伤害（\\s[0]）！",
                ),
                // Control-only placeholder entry MUST NOT become a wildcard template.
                ("\\c[1]\\cself[5]\\c[0]", "\\c[2]\\cself[5]\\c[0]"),
            ],
        ))
        .unwrap(),
    );

    let mut world = WorldState::new();
    world.set_text_hook(Some(hook));
    let ce_id = 785u32;
    let ce_base = (ce_id * 100) as i32;
    let ctx = VarContext {
        common_event: Some(ce_id),
        ..VarContext::default()
    };
    world.commons.set_number(ce_base + 31, 2);
    world
        .commons
        .set_string(ce_base + 8, "フェイネスト".to_owned())
        .unwrap();

    // Pre-expand template into `cself[5]` just like WOLF `op=122` mode 0 does before `op=150`.
    let pre_expanded = world
        .expand_text(
            "\\sp[\\cself[31]]ここは精霊達の力でつくられた\n精霊の国「\\cself[8]」",
            ctx,
        )
        .unwrap();
    assert_eq!(
        pre_expanded,
        "\\sp[2]ここは精霊達の力でつくられた\n精霊の国「フェイネスト」"
    );
    world
        .commons
        .set_string(ce_base + 5, pre_expanded.clone())
        .unwrap();

    let mut pictures = PictureManager::new(800, 600).unwrap();
    let mut lib = ProgramLibrary::new();
    let prog = ProgramId::Common(ce_id);
    let pic_args = |pic_id: i32| vec![0x20, pic_id, 0, 1, 1, 1, 255, 16, 16, 100, 0, 0];
    lib.register_program(
        prog.clone(),
        "ce785",
        vec![
            // 1. Direct unexpanded `op=150` variant 2 template containing `\cself[31]` + `\cself[8]`
            raw_cmd(
                150,
                0,
                &pic_args(10),
                &["\\sp[\\cself[31]]ここは精霊達の力でつくられた\n精霊の国「\\cself[8]」"],
            ),
            // 2. Indirect `op=150` variant 2 displaying `op=122`-pre-expanded `\cself[5]`
            raw_cmd(150, 0, &pic_args(11), &["\\f[20]\\cself[5]"]),
        ],
    );

    let mut vm = Vm::new(VmConfig::default());
    vm.spawn_main_if_idle(prog, ctx, &lib).unwrap();
    vm.tick(
        &lib,
        &mut world,
        &InputState::default(),
        &mut VmSubsystems {
            pictures: Some(&mut pictures),
            ..VmSubsystems::default()
        },
    )
    .unwrap();

    let scene = pictures.emit_render_scene(Vec::new()).unwrap();
    let ov_direct = scene
        .text_overlays
        .iter()
        .find(|ov| ov.picture_id == 10)
        .expect("direct template text picture 10");
    assert_eq!(
        ov_direct.text,
        "这里是由精灵之力缔造的\n精灵之国「费内斯特」"
    );

    let ov_indirect = scene
        .text_overlays
        .iter()
        .find(|ov| ov.picture_id == 11)
        .expect("pre-expanded text picture 11");
    assert_eq!(
        ov_indirect.text,
        "这里是由精灵之力缔造的\n精灵之国「费内斯特」"
    );

    // Original `cself[5]` and `cself[8]` remain completely unmutated!
    assert_eq!(world.commons.string(ce_base + 5), pre_expanded);
    assert_eq!(world.commons.string(ce_base + 8), "フェイネスト");

    // 3. Reordered placeholders (`\s[0]` & `\v[1]`) + control-only wildcard rejection.
    let hook_ref = world.text_hook().unwrap();
    assert_eq!(
        hook_ref
            .resolve_text("フェイネストは120ダメージを受けた！")
            .as_deref(),
        Some("受到了120点伤害（费内斯特）！")
    );
    assert_eq!(
        hook_ref.resolve_text("\\c[1]未知の未翻訳テキスト\\c[0]"),
        None,
        "control-only placeholder entry must never rewrite arbitrary colored strings"
    );
}
