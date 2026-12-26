//! Unit & end-to-end headless CLI tests verifying `<SCREENSHOT>`, `<MAP_SCREENSHOT>`,
//! opacity-0 delayed captures, `<CUT/...><SCREENSHOT>`, nested captures, and `161`/`162`
//! transition capture replay in `wolf-cli` (`#120`).

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use wolf_core::render_scene::{
    BlendMode, CaptureRequest, DrawQuad, QuadGeometry, RenderLayer, RenderScene, TextureRef, UvRect,
};
use wolf_media::{RgbaImage, decode_image, encode_png};

use super::{BootOptions, CliCaptureHistory, boot_game};
use crate::synth_game::{SynthGameOptions, build_synth_game_entries};

fn temp_test_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wolf_cli_capture_test_{tag}_{}_{nanos}",
        std::process::id()
    ));
    assert!(fs::create_dir_all(&dir).is_ok(), "create temp test dir");
    dir
}

fn solid_quad(layer: RenderLayer, texture: TextureRef, rgb_tint: [i16; 3]) -> DrawQuad {
    DrawQuad {
        layer,
        texture,
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 32.0,
            height: 24.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint,
        blend: BlendMode::Normal,
        masked: false,
    }
}

fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_raw_u32(out: &mut Vec<u8>, raw: &[u8]) {
    push_u32(out, (raw.len() + 1) as u32);
    out.extend_from_slice(raw);
    out.push(0);
}

fn encode_cmd(opcode: u32, args: &[i32], indent: u8, strings: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    out.push((args.len() + 1) as u8);
    push_u32(&mut out, opcode);
    for &a in args {
        push_i32(&mut out, a);
    }
    out.push(indent);
    out.push(strings.len() as u8);
    for s in strings {
        push_raw_u32(&mut out, s);
    }
    out.push(0);
    out
}

fn cmd_show_pic(id: i32, text: &str, x: i32, y: i32, scale: i32, opacity: i32) -> Vec<u8> {
    encode_cmd(
        150,
        &[0, id, 0, 1, 1, 1, opacity, x, y, scale, 0],
        0,
        &[text.as_bytes()],
    )
}

fn cmd_move_pic(id: i32, x: i32, y: i32, scale: i32, opacity: i32) -> Vec<u8> {
    // Native WOLF `op=150` Move uses `-1_000_000` in `args[5]` ("unchanged pattern"); `0` hides
    // File/Screenshot pictures in native `GamePro.exe` (`#121`).
    encode_cmd(
        150,
        &[1, id, 0, 0, 0, -1_000_000, opacity, x, y, scale, 0],
        0,
        &[],
    )
}

fn cmd_erase_pic(id: i32) -> Vec<u8> {
    encode_cmd(150, &[2, id, 0], 0, &[])
}

fn build_test_map0(cmds: &[Vec<u8>]) -> Vec<u8> {
    let (width, height) = (20u32, 15u32);
    let mut out = vec![0u8; 10];
    out.extend_from_slice(b"WOLFM\0");
    out.push(0x00);
    out.extend_from_slice(&[0, 0, 0]);
    push_u32(&mut out, 100);
    out.push(0x66);
    push_raw_u32(&mut out, b"CaptureTestMap");
    push_u32(&mut out, 0);
    push_u32(&mut out, width);
    push_u32(&mut out, height);
    push_u32(&mut out, 1);
    let cells = (width * height) as usize;
    for _ in 0..cells {
        push_i32(&mut out, 0);
    }
    for _ in 0..(cells * 2) {
        push_i32(&mut out, 100_000);
    }
    out.extend_from_slice(&[0x6F, 0x39, 0x30, 0x00, 0x00]);
    push_u32(&mut out, 0);
    push_raw_u32(&mut out, b"CaptureDriver");
    push_u32(&mut out, 0);
    push_u32(&mut out, 0);
    push_u32(&mut out, 1);
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.push(0x79);
    push_i32(&mut out, -1);
    push_raw_u32(&mut out, b"");
    out.extend_from_slice(&[2, 1, 255, 0]);
    let mut cond = [0u8; 37];
    cond[0] = 1; // autorun
    cond[1] = (2 << 4) | 1; // V[1] == 0
    cond[5..9].copy_from_slice(&2_000_001i32.to_le_bytes());
    out.extend_from_slice(&cond);
    out.extend_from_slice(&[2, 3, 3, 0, 0x02, 0x00]);
    push_u32(&mut out, 0);
    push_u32(&mut out, cmds.len() as u32);
    for c in cmds {
        out.extend_from_slice(c);
    }
    push_u32(&mut out, 4);
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.push(0x7A);
    out.push(0x70);
    out.push(0x66);
    out
}

fn solid_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    let mut pixels = Vec::with_capacity((width as usize) * (height as usize) * 4);
    for _ in 0..(width as usize) * (height as usize) {
        pixels.extend_from_slice(&rgba);
    }
    match encode_png(&RgbaImage {
        width,
        height,
        pixels,
    }) {
        Ok(bytes) => bytes,
        Err(err) => panic!("encode solid test png: {err}"),
    }
}

fn pixel_rgb(img: &RgbaImage, x: u32, y: u32) -> [u8; 3] {
    let idx = ((y as usize) * (img.width as usize) + (x as usize)) * 4;
    [img.pixels[idx], img.pixels[idx + 1], img.pixels[idx + 2]]
}

#[test]
fn cli_capture_history_tracks_tick1_opacity0_and_nested_replay_order() {
    let mut history = CliCaptureHistory::default();

    // Tick 1: `<SCREENSHOT>` (id=1) + `<MAP_SCREENSHOT>` (id=2) with no prior frame.
    let mut tick1 = RenderScene::new(32, 24);
    tick1.quads.push(solid_quad(
        RenderLayer::MapTilePriority0,
        TextureRef::SolidWhite,
        [-200, 0, -200],
    ));
    tick1.quads.push(solid_quad(
        RenderLayer::MapFloorPicture(-1),
        TextureRef::MapCapture { capture_id: 2 },
        [0, 0, 0],
    ));
    tick1.capture_requests.push(CaptureRequest {
        capture_id: 1,
        viewport: [32, 24],
        map_only: false,
    });
    tick1.capture_requests.push(CaptureRequest {
        capture_id: 2,
        viewport: [32, 24],
        map_only: true,
    });
    history.record_tick(None, &tick1);

    // Tick 2: opacity-0 `<SCREENSHOT>` (id=3) via capture_requests captures Tick 1.
    let mut tick2 = RenderScene::new(32, 24);
    tick2.capture_requests.push(CaptureRequest {
        capture_id: 3,
        viewport: [32, 24],
        map_only: false,
    });
    tick2.quads.push(solid_quad(
        RenderLayer::UiPicture(100_001),
        TextureRef::ScreenCapture { capture_id: 3 },
        [0, 0, 0],
    ));
    history.record_tick(Some(&tick1), &tick2);

    // Tick 3: nested `<SCREENSHOT>` (id=4) captures Tick 2 (which displays Capture #3).
    let mut tick3 = RenderScene::new(32, 24);
    tick3.quads.push(solid_quad(
        RenderLayer::UiPicture(100_002),
        TextureRef::ScreenCapture { capture_id: 4 },
        [0, 0, 0],
    ));
    history.record_tick(Some(&tick2), &tick3);

    // Dependency order for Tick 3 must replay Map(2) -> Screen(1) -> Screen(3) -> Screen(4)
    // (every inner capture strictly before its parent).
    let order = history.replay_order(&tick3);
    let Some(pos3) = order
        .iter()
        .position(|k| *k == super::captures::CliCaptureKey::Screen(3))
    else {
        panic!("capture 3 must be in replay order: {order:?}");
    };
    let Some(pos4) = order
        .iter()
        .position(|k| *k == super::captures::CliCaptureKey::Screen(4))
    else {
        panic!("capture 4 must be in replay order: {order:?}");
    };
    assert!(pos3 < pos4, "nested capture 3 must replay before capture 4");

    // Tick-1 MapCapture(2) must exclude its own self-referencing quad while retaining map tile.
    let Some(map2) = history.get(super::captures::CliCaptureKey::Map(2)) else {
        panic!("tick1 map capture must exist");
    };
    assert_eq!(map2.quads.len(), 1);
    assert_eq!(map2.quads[0].layer, RenderLayer::MapTilePriority0);

    history.clear();
    assert!(history.replay_order(&tick3).is_empty());
}

#[test]
fn boot_game_renders_real_screenshot_and_map_screenshot_captures_in_cli_dump() {
    let dir = temp_test_dir("e2e_captures");
    let game_dir = dir.join("game");
    let entries = match build_synth_game_entries(&SynthGameOptions { bgm_seconds: 1 }) {
        Ok(e) => e,
        Err(err) => panic!("build base synth entries: {err}"),
    };
    for (rel, bytes) in entries {
        let path = game_dir.join(&rel);
        if let Some(parent) = path.parent() {
            assert!(fs::create_dir_all(parent).is_ok(), "create game parent dir");
        }
        assert!(fs::write(&path, bytes).is_ok(), "write base entry");
    }

    // Add distinct solid test images (640x480 viewport).
    assert!(
        fs::write(
            game_dir.join("Data/Picture/red.png"),
            solid_png(640, 480, [235, 30, 30, 255]),
        )
        .is_ok(),
        "write red.png"
    );
    assert!(
        fs::write(
            game_dir.join("Data/Picture/blue.png"),
            solid_png(640, 480, [30, 60, 245, 255]),
        )
        .is_ok(),
        "write blue.png"
    );
    assert!(
        fs::write(
            game_dir.join("Data/Picture/yellow.png"),
            solid_png(320, 240, [245, 225, 30, 255]),
        )
        .is_ok(),
        "write yellow.png"
    );

    // Author Map000 exercising:
    // - Panel 1 (0, 0):    Tick-1 `<SCREENSHOT>` -> black (no prior frame)
    // - Panel 2 (160, 0):  Tick-1 `<MAP_SCREENSHOT>` -> live blue synth map tiles (non-black!)
    // - Panel 3 (320, 0):  Multi-tick RED `<SCREENSHOT>` after erasing red.png -> RED
    // - Panel 4 (480, 0):  Opacity-0 RED `<SCREENSHOT>` revealed AFTER red.png erased -> RED
    // - Panel 5 (0, 240):  Nested `<SCREENSHOT>` capturing the 4 panels above -> TL black, TR red
    // - Panel 6 (160, 240): `<MAP_SCREENSHOT>` while full-screen BLUE UI covers screen -> map (NOT blue UI!)
    // - Panel 7 (320, 240): `<CUT/X0-320/Y0-240><SCREENSHOT>` of top-left yellow.png -> YELLOW
    let cmds = vec![
        cmd_show_pic(10, "<SCREENSHOT>", 0, 0, 25, 255),
        cmd_show_pic(11, "<MAP_SCREENSHOT>", 160, 0, 25, 255),
        encode_cmd(180, &[3], 0, &[]),
        cmd_show_pic(9001, "Picture/red.png", 0, 0, 100, 255),
        encode_cmd(180, &[3], 0, &[]),
        cmd_show_pic(20, "<SCREENSHOT>", 320, 0, 25, 255),
        cmd_show_pic(21, "<SCREENSHOT>", 480, 0, 25, 0),
        cmd_erase_pic(9001),
        encode_cmd(180, &[3], 0, &[]),
        cmd_move_pic(21, 480, 0, 25, 255),
        encode_cmd(180, &[3], 0, &[]),
        cmd_show_pic(30, "<SCREENSHOT>", 0, 240, 25, 255),
        encode_cmd(180, &[3], 0, &[]),
        cmd_show_pic(109_001, "Picture/blue.png", 0, 0, 100, 255),
        encode_cmd(180, &[3], 0, &[]),
        cmd_show_pic(105_002, "<MAP_SCREENSHOT>", 160, 240, 25, 255),
        cmd_erase_pic(109_001),
        encode_cmd(180, &[3], 0, &[]),
        cmd_show_pic(9003, "Picture/yellow.png", 0, 0, 100, 255),
        encode_cmd(180, &[3], 0, &[]),
        cmd_show_pic(40, "<CUT/X0-320/Y0-240><SCREENSHOT>", 320, 240, 50, 255),
        cmd_erase_pic(9003),
        encode_cmd(180, &[3], 0, &[]),
        // Set V[1] = 1 so autorun completes cleanly
        encode_cmd(121, &[2_000_001, 1, 0, 0], 0, &[]),
    ];
    assert!(
        fs::write(
            game_dir.join("Data/MapData/Map000.mps"),
            build_test_map0(&cmds),
        )
        .is_ok(),
        "write capture Map000.mps"
    );

    let dump_png = dir.join("final.png");
    let report = match boot_game(
        &game_dir,
        &BootOptions {
            ticks: 40,
            dump_frame: Some(dump_png.clone()),
            ..BootOptions::default()
        },
    ) {
        Ok(r) => r,
        Err(err) => panic!("boot_game must succeed: {err}"),
    };

    assert!(report.boot_ok, "boot failed: {:?}", report.boot_error);
    assert!(
        report.step_error.is_none(),
        "step_error: {:?}",
        report.step_error
    );
    assert_eq!(report.final_picture_count, 7);
    assert!(
        report.frame_render_warnings.is_empty(),
        "unexpected render warnings: {:?}",
        report.frame_render_warnings
    );

    let png_bytes = match fs::read(&dump_png) {
        Ok(b) => b,
        Err(err) => panic!("read dumped frame png: {err}"),
    };
    let img = match decode_image(&png_bytes) {
        Ok(i) => i,
        Err(err) => panic!("decode dumped frame png: {err}"),
    };
    assert_eq!((img.width, img.height), (640, 480));

    // Panel 1 (0..160, 0..120): Tick-1 <SCREENSHOT> is black (no prior frame).
    assert_eq!(pixel_rgb(&img, 80, 60), [0, 0, 0]);

    // Panel 2 (160..320, 0..120): Tick-1 <MAP_SCREENSHOT> is live map tiles (non-black blue synth tiles).
    let p2 = pixel_rgb(&img, 240, 60);
    assert!(
        p2[2] > 60,
        "Tick-1 <MAP_SCREENSHOT> must render map tiles, got {p2:?}"
    );

    // Panel 3 (320..480, 0..120): Multi-tick RED <SCREENSHOT> (red.png erased!) -> exact RED!
    let p3 = pixel_rgb(&img, 400, 60);
    assert!(
        p3[0] >= 225 && p3[1] <= 40 && p3[2] <= 40,
        "multi-tick <SCREENSHOT> must render captured RED, got {p3:?}"
    );

    // Panel 4 (480..640, 0..120): Opacity-0 delayed-reveal <SCREENSHOT> -> exact RED!
    let p4 = pixel_rgb(&img, 560, 60);
    assert!(
        p4[0] >= 225 && p4[1] <= 40 && p4[2] <= 40,
        "opacity-0 delayed-reveal <SCREENSHOT> must freeze creation-tick RED, got {p4:?}"
    );

    // Panel 5 (0..160, 240..360): Nested capture #30 has miniature Panel 3 RED at (100, 255)!
    let p5_nested_red = pixel_rgb(&img, 100, 255);
    assert!(
        p5_nested_red[0] >= 220 && p5_nested_red[1] <= 45 && p5_nested_red[2] <= 45,
        "nested <SCREENSHOT> must contain miniature RED capture from Panel 3, got {p5_nested_red:?}"
    );

    // Panel 6 (160..320, 240..360): <MAP_SCREENSHOT> under full-screen blue UI (30,60,245) must
    // capture underlying map tiles (blue channel <= 160, NOT 245 from UI picture!).
    let p6 = pixel_rgb(&img, 240, 300);
    assert!(
        p6[2] > 60 && p6[2] < 200,
        "multi-tick <MAP_SCREENSHOT> must render map tiles without blue UI (245), got {p6:?}"
    );

    // Panel 7 (320..480, 240..360): <CUT/X0-320/Y0-240><SCREENSHOT> of yellow.png -> exact YELLOW!
    let p7 = pixel_rgb(&img, 400, 300);
    assert!(
        p7[0] >= 235 && p7[1] >= 215 && p7[2] <= 45,
        "<CUT/...><SCREENSHOT> must render captured YELLOW crop, got {p7:?}"
    );

    let _ = fs::remove_dir_all(&dir);
}
