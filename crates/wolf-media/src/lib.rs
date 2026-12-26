#![forbid(unsafe_code)]
//! Pure-Rust, WASM-compatible media primitives for `wolf-web`:
//!
//! - [`image`]: Signature-driven PNG, JPEG, BMP, TGA, and GIF decoding + PNG/JPEG encoding with strict limits.
//! - [`audio`]: Symphonia + pure-Rust `rusty-opus` decoding for OGG Vorbis, Ogg Opus, FLAC (`LOOPSTART`/`LOOPLENGTH`), MP4/M4A (AAC/ALAC/MP3/Opus), ADTS AAC, MP3, and WAV (PCM & ADPCM) + MIDI (`MThd`) hook.
//! - [`mixer`]: Deterministic stereo `f32` software mixer with BGM/BGS/SE groups, gain, pan, pitch resampling, looping, and fades.
//! - [`font`]: Pure-Rust OpenType/TrueType/TTC font bank, text metrics, circular outlines, and bounded LRU glyph cache.

pub mod audio;
pub mod error;
pub mod font;
pub mod image;
pub mod mixer;

pub use audio::{
    AudioByteSource, AudioClip, AudioDecodeLimits, AudioFormat, AudioStream, AudioStreamStats,
    DEFAULT_SEEK_ANCHOR_STRIDE_FRAMES, LOOP_HOT_CACHE_FRAMES, MAX_AUDIO_FRAMES,
    MAX_AUDIO_INPUT_BYTES, MAX_SAMPLE_RATE, MAX_SEEK_ANCHORS, MAX_SF2_BYTES, MIN_SAMPLE_RATE,
    MidiHeader, MidiSynth, NullMidiSynth, OpusHead, RustySynthMidi, SoundFontBank,
    audio_duration_ms, audio_duration_ms_from_source, decode_audio, decode_audio_with_hint,
    decode_audio_with_limits, detect_audio_format, is_midi, is_supported_audio,
    is_supported_audio_extension, normalize_audio_extension_hint, parse_midi_header,
    parse_opus_head, validate_sample_rate,
};
pub use error::MediaError;
pub use font::{
    CachedGlyph, CjkFontRegion, DEFAULT_GLYPH_CACHE_BYTES, DEFAULT_GLYPH_CACHE_ENTRIES, FontBank,
    FontId, FontSelector, GlyphCacheConfig, GlyphCacheStats, MAX_COLLECTION_FACES, MAX_FONT_BYTES,
    MAX_FONT_SIZE_PX, MAX_OUTLINE_WIDTH, MAX_TEXT_INPUT_BYTES, MIN_FONT_SIZE_PX, RasterizedText,
    SC_CORE_COVERAGE_PROBE, SC_EXTENDED_COVERAGE_PROBE, ScFontAssessment, TextMetrics, TextStyle,
    apply_circular_outline, assess_sc_font_bytes, is_cjk_sc_priority_char,
    is_placeholder_notdef_font,
};
pub use image::{
    ImageFormat, MAX_IMAGE_HEIGHT, MAX_IMAGE_INPUT_BYTES, MAX_IMAGE_PIXELS, MAX_IMAGE_RGBA_BYTES,
    MAX_IMAGE_WIDTH, RgbaImage, decode_image, decode_image_with_format, detect_image_format,
    encode_jpeg, encode_png, probe_image_dimensions, validate_dimensions,
};
pub use mixer::{
    AudioGroup, DEFAULT_MAX_VOICES, MAX_LINEAR_GAIN, MAX_PITCH_RATIO, MAX_VOICES_CAP,
    MIN_PITCH_RATIO, PlayParams, SoftwareMixer, VoiceId, pan_gains, wolf_gain_to_linear,
    wolf_pitch_percent_to_ratio,
};
