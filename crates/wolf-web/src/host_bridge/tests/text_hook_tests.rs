use super::*;
use wolf_core::text_hook::{TEXT_HOOK_FLAG_FONT_PRIORITY, TEXT_HOOK_MAGIC, TEXT_HOOK_VERSION};

fn build_rthk(flags: u32, by_text: &[(&str, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(TEXT_HOOK_MAGIC);
    out.extend_from_slice(&TEXT_HOOK_VERSION.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    // empty speakers + empty by_id
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(by_text.len() as u32).to_le_bytes());
    for &(k, v) in by_text {
        out.extend_from_slice(&(k.len() as u32).to_le_bytes());
        out.extend_from_slice(k.as_bytes());
        out.extend_from_slice(&(v.len() as u32).to_le_bytes());
        out.extend_from_slice(v.as_bytes());
    }
    out
}

#[test]
fn host_bridge_set_text_hook_enables_sc_font_priority_and_rejects_malformed() {
    let mut bridge = WebHostBridge::new("text-hook-test", 48_000).unwrap();
    assert!(!bridge.text_hook_font_priority());
    assert!(!bridge.font_bank().sc_font_priority());

    // Malformed payload is strictly rejected.
    assert!(bridge.set_text_hook(b"BADMAGIC".to_vec()).is_err());
    assert!(!bridge.text_hook_font_priority());

    // Register a bundled-like slot-0 font first so `face_count() > 0` without host fallback.
    let jp_ttf = build_minimal_ttf('A');
    bridge.register_font_bytes(jp_ttf, Some(0)).unwrap();
    assert!(!bridge.is_fallback_font_registered());
    assert!(!bridge.needs_fallback_font());

    // Loading a text hook with `font_priority = true` activates SC priority and requests fallback font!
    let rthk = build_rthk(TEXT_HOOK_FLAG_FONT_PRIORITY, &[("こんにちは", "你好")]);
    bridge.set_text_hook(rthk).unwrap();
    assert!(bridge.text_hook_font_priority());
    assert!(bridge.font_bank().sc_font_priority());
    assert!(bridge.needs_fallback_font());

    // Once host fallback font (`slot = None`) registers, `needs_fallback_font()` clears.
    let sc_ttf = build_minimal_ttf('你');
    bridge.register_font_bytes(sc_ttf, None).unwrap();
    assert!(bridge.is_fallback_font_registered());
    assert!(!bridge.needs_fallback_font());
}
