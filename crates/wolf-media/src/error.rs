//! Error types for pure-Rust media decoding, mixing, and font rendering.

use thiserror::Error;

/// Unified error type returned by `wolf-media` image, audio, mixer, and font APIs.
#[derive(Debug, Error)]
pub enum MediaError {
    /// Image width or height is zero or exceeds the hard limit (`8192`).
    #[error("invalid image dimensions: {width}x{height}")]
    InvalidDimensions { width: u32, height: u32 },

    /// Image pixel count exceeds the hard limit (`16_000_000` pixels).
    #[error("image pixel count {pixels} exceeds limit {limit}")]
    PixelLimitExceeded { pixels: u64, limit: u64 },

    /// Supplied pixel buffer length does not match `width * height * 4`.
    #[error("pixel buffer length mismatch: expected {expected} bytes, got {actual}")]
    BufferSizeMismatch { expected: usize, actual: usize },

    /// Encoded media input exceeds the configured safety limit.
    #[error("media input size {actual} bytes exceeds limit {limit}")]
    InputTooLarge { actual: usize, limit: usize },

    /// Input bytes did not match any supported image signature (PNG, JPEG, BMP, TGA).
    #[error("unsupported or unrecognized image format")]
    UnsupportedImageFormat,

    /// Underlying image decoder failure.
    #[error("image decode error: {0}")]
    ImageDecode(String),

    /// Underlying image encoder failure.
    #[error("image encode error: {0}")]
    ImageEncode(String),

    /// Input bytes did not match any supported PCM audio format.
    #[error("unsupported or unrecognized audio format")]
    UnsupportedAudioFormat,

    /// Input is a Standard MIDI File (`MThd`), which must be played via a `MidiSynth`.
    #[error("MIDI stream cannot be decoded as static PCM; route to a MidiSynth backend")]
    MidiRequiresSynth,

    /// Invalid Standard MIDI File header or payload.
    #[error("invalid MIDI data: {0}")]
    InvalidMidi(String),

    /// Underlying audio decoder failure.
    #[error("audio decode error: {0}")]
    AudioDecode(String),

    /// Sample rate is outside the supported range (`8000..=192000` Hz).
    #[error("invalid sample rate: {0} Hz")]
    InvalidSampleRate(u32),

    /// Decoded audio frame count exceeds the configured safety limit.
    #[error("audio frame count {frames} exceeds limit {limit}")]
    AudioFrameLimitExceeded { frames: usize, limit: usize },

    /// Decoded audio contains zero frames or an odd interleaved sample count.
    #[error("invalid PCM buffer: {0}")]
    InvalidPcm(String),

    /// Active mixer voice count reached the bounded maximum.
    #[error("mixer voice limit ({0}) reached")]
    VoiceLimitExceeded(usize),

    /// Referenced voice ID is not active in the mixer.
    #[error("voice {0} is not active")]
    VoiceNotFound(u64),

    /// Audio playback parameter (gain, pitch, fade duration, seek position) is invalid.
    #[error("invalid audio parameter: {0}")]
    InvalidAudioParameter(String),

    /// Font binary data could not be parsed as TTF, OTF, or TTC.
    #[error("font load error: {0}")]
    FontLoad(String),

    /// No registered or fallback font face is available to measure or rasterize text.
    #[error("no font face registered in FontBank")]
    NoFontAvailable,

    /// Font size is outside the valid WOLF range (`2..=999` px).
    #[error("invalid font size: {0} px")]
    InvalidFontSize(u32),

    /// Circular outline width exceeds the native WOLF bound (`0..=9`).
    #[error("invalid outline width {0}: must be in 0..=9")]
    InvalidOutlineWidth(u8),

    /// Input text exceeds byte bounds or contains disallowed NUL bytes.
    #[error("invalid text input: {0}")]
    InvalidTextInput(String),
}
