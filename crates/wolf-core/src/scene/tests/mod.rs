use super::*;
use wolf_data::{
    PageCondition, PageConditions, PageGraphic, PageMovement, Span, TextEncoding, WolfString,
};

fn ws(s: &str) -> WolfString {
    WolfString {
        span: Span::new(0, 0),
        raw: s.as_bytes().to_vec(),
        text: s.to_owned(),
        encoding: TextEncoding::Utf8,
    }
}

fn make_tileset(slots: usize) -> TileSet {
    let mut images = vec![ws("MapChip/base.png")];
    for i in 1..slots {
        images.push(ws(&format!("MapChip/auto_{i}.png")));
    }
    TileSet {
        span: Span::new(0, 0),
        name: ws("TestSet"),
        images,
        tags: vec![0; 512],
        flags_marker: 0,
        flags: vec![0; 512],
    }
}

fn make_page(trigger: u8, cond_op: u8, cond_var: i32, cond_val: i32, dir: u8) -> Page {
    let mut conds = [PageCondition {
        op: 0,
        var: 0,
        value: 0,
    }; 4];
    conds[0] = PageCondition {
        op: cond_op,
        var: cond_var,
        value: cond_val,
    };
    Page {
        span: Span::new(0, 0),
        graphic: PageGraphic {
            tile_id: -1,
            name: ws("CharaChip/npc.png"),
            direction: dir,
            frame: 1,
            opacity: 255,
            render_mode: 0,
        },
        conditions: PageConditions {
            trigger,
            conditions: conds,
            raw: vec![0; 37],
        },
        movement: PageMovement {
            animation_speed: 2,
            move_speed: 3,
            move_frequency: 3,
            move_type: 0,
        },
        flags: 0x01,
        route_flags: 0,
        routes: vec![],
        commands: vec![],
        features_count: 4,
        shadow_graphic: 0,
        collision_width: 0,
        collision_height: 0,
        page_transfer: None,
        extra_features: vec![],
    }
}

fn sample_map(w: u32, h: u32, layers: u32, events: Vec<MapEvent>) -> Map {
    Map {
        version: 103,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0x66,
        label: ws("TestMap"),
        tileset: 0,
        width: w,
        height: h,
        unknown: None,
        layers,
        tiles: Some(vec![0; (layers * w * h) as usize]),
        tiles_span: Span::new(0, 0),
        events,
    }
}

fn make_wave13_event(id: u32, tx: u32, ty: u32, shadow_graphic: u8) -> MapEvent {
    let mut page = make_page(0, 0, 0, 0, 2);
    page.movement.move_speed = 5;
    page.shadow_graphic = shadow_graphic;
    MapEvent {
        span: Span::new(0, 0),
        id,
        name: ws(&format!("Ev{id}")),
        x: tx,
        y: ty,
        pages: vec![page],
    }
}

fn make_wave13_config(cfg_bytes: Vec<u8>) -> GameConfig {
    GameConfig {
        is_utf8: true,
        had_guidelines_notice: false,
        configuration: cfg_bytes,
        string_count: 8,
        title: ws("Wave13"),
        decrypt_key_len: 0,
        font: ws(""),
        fallback_fonts: vec![],
        default_character_graphic: ws("CharaChip/hero.png"),
        extra_strings: vec![],
        declared_size: 0,
        stored_size: 0,
        unknown_size: 0,
        unknown_words: vec![0; 48],
        internal_offsets: [0, 0],
        opaque_tail: vec![],
        opaque_tail_span: Span::new(0, 0),
    }
}

fn make_wave13_route_cmd(target: i32, routes: Vec<RouteCommand>) -> RawCommand {
    RawCommand {
        span: Span::new(0, 0),
        opcode: 201,
        indent: 0,
        args: vec![target],
        strings: vec![],
        movement: Some(Box::new(MoveData {
            flags: 0,
            unknown: [0; 5],
            routes,
        })),
        extension: None,
        terminator: 0,
    }
}

fn make_wave13_party_cmd(flag: i32) -> RawCommand {
    RawCommand {
        span: Span::new(0, 0),
        opcode: 270,
        indent: 0,
        args: vec![flag],
        strings: vec![],
        movement: None,
        extension: None,
        terminator: 0,
    }
}

mod suite_01;
mod suite_02;
mod suite_03;
mod suite_04;
mod suite_05;
mod suite_06;
