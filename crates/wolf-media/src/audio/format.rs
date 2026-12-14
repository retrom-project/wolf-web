//! Audio container signature probing, extension normalization, and duration math.

/// Supported audio container/stream formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioFormat {
    /// Ogg Vorbis (`.ogg`, `.oga`).
    OggVorbis,
    /// Ogg Opus (`.opus`, or `.ogg`/`.oga` carrying an `OpusHead` stream).
    OggOpus,
    /// Native FLAC (`fLaC`) or Ogg-encapsulated FLAC (`.flac`, `.oga`).
    Flac,
    /// ISO Base Media File Format audio container (`.m4a`, `.mp4`, carrying AAC-LC, ALAC, MP3, or Opus).
    Mp4,
    /// Raw ADTS AAC elementary stream (`.aac`).
    Aac,
    /// MPEG Layer III (`.mp3`), optionally preceded by an ID3v2 tag.
    Mp3,
    /// RIFF WAVE (`.wav`, PCM 8/16/24/32-bit, IEEE float, IMA/MS ADPCM).
    Wav,
    /// Standard MIDI File (`.mid`, `.midi`, `MThd`).
    Midi,
}

/// Return `true` if `bytes` begins with the Standard MIDI File header magic (`MThd`).
#[inline]
pub fn is_midi(bytes: &[u8]) -> bool {
    bytes.starts_with(b"MThd")
}

/// Return `true` if `bytes` matches any audio container or stream signature supported by `wolf-media`.
#[inline]
pub fn is_supported_audio(bytes: &[u8]) -> bool {
    detect_audio_format(bytes).is_some()
}

/// Return `true` if file extension `ext` (case-insensitive, optional leading `.`) is supported by `wolf-media`.
pub fn is_supported_audio_extension(ext: &str) -> bool {
    normalize_audio_extension_hint(ext).is_some()
}

/// Normalize a filename or bare extension into a canonical lowercase audio extension hint
/// (`"ogg"`, `"oga"`, `"opus"`, `"flac"`, `"m4a"`, `"mp4"`, `"aac"`, `"mp3"`, `"wav"`, `"mid"`).
pub fn normalize_audio_extension_hint(path_or_ext: &str) -> Option<&'static str> {
    let base = path_or_ext
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path_or_ext);
    let ext = match base.rsplit_once('.') {
        Some((_, suffix)) => suffix,
        None => base,
    }
    .trim();
    if ext.eq_ignore_ascii_case("ogg") {
        Some("ogg")
    } else if ext.eq_ignore_ascii_case("oga") {
        Some("oga")
    } else if ext.eq_ignore_ascii_case("opus") {
        Some("opus")
    } else if ext.eq_ignore_ascii_case("flac") {
        Some("flac")
    } else if ext.eq_ignore_ascii_case("m4a") {
        Some("m4a")
    } else if ext.eq_ignore_ascii_case("mp4") {
        Some("mp4")
    } else if ext.eq_ignore_ascii_case("aac") {
        Some("aac")
    } else if ext.eq_ignore_ascii_case("mp3") {
        Some("mp3")
    } else if ext.eq_ignore_ascii_case("wav") {
        Some("wav")
    } else if ext.eq_ignore_ascii_case("mid") || ext.eq_ignore_ascii_case("midi") {
        Some("mid")
    } else {
        None
    }
}

/// Detect audio format from leading binary signatures.
pub fn detect_audio_format(bytes: &[u8]) -> Option<AudioFormat> {
    if is_midi(bytes) {
        return Some(AudioFormat::Midi);
    }
    if bytes.starts_with(b"fLaC") {
        return Some(AudioFormat::Flac);
    }
    if bytes.starts_with(b"OggS") {
        return Some(detect_ogg_codec_format(bytes));
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return Some(AudioFormat::Wav);
    }
    if is_isomp4_audio_container(bytes) {
        return Some(AudioFormat::Mp4);
    }
    if bytes.starts_with(b"ID3") {
        if let Some(payload) = skip_id3v2_tag(bytes) {
            if payload.starts_with(b"fLaC") {
                return Some(AudioFormat::Flac);
            }
            if has_adts_aac_sync(payload) {
                return Some(AudioFormat::Aac);
            }
        }
        return Some(AudioFormat::Mp3);
    }
    if has_adts_aac_sync(bytes) {
        return Some(AudioFormat::Aac);
    }
    if has_mpeg_audio_sync(bytes) {
        return Some(AudioFormat::Mp3);
    }
    None
}

/// Inspect the first Ogg BOS page packet signature to distinguish Opus, FLAC, and Vorbis.
fn detect_ogg_codec_format(bytes: &[u8]) -> AudioFormat {
    if let Some(first_packet) = first_ogg_page_payload(bytes) {
        if first_packet.starts_with(b"OpusHead") {
            return AudioFormat::OggOpus;
        }
        if first_packet.starts_with(b"\x7fFLAC") {
            return AudioFormat::Flac;
        }
    }
    AudioFormat::OggVorbis
}

/// Return the payload bytes of the first Ogg page (slice starting right after the segment table).
pub(super) fn first_ogg_page_payload(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < 27 || &bytes[..4] != b"OggS" || bytes[4] != 0 {
        return None;
    }
    let page_segments = usize::from(bytes[26]);
    let header_len = 27 + page_segments;
    if bytes.len() < header_len {
        return None;
    }
    let body_len: usize = bytes[27..header_len].iter().map(|&b| usize::from(b)).sum();
    let body_end = header_len.checked_add(body_len)?.min(bytes.len());
    Some(&bytes[header_len..body_end])
}

fn is_isomp4_audio_container(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || &bytes[4..8] != b"ftyp" {
        return false;
    }
    let box_size = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    // ISO BMFF box size is either 0 (to EOF), 1 (64-bit extended), or >= 16 bytes for `ftyp`.
    if box_size != 0 && box_size != 1 && box_size < 16 {
        return false;
    }
    let major_brand = &bytes[8..12];
    if !major_brand.iter().all(|&b| (0x20..=0x7E).contains(&b)) {
        return false;
    }
    // Exclude image-only ISO BMFF brands (AVIF / HEIF / HEIC).
    !matches!(
        major_brand,
        b"avif" | b"avis" | b"heic" | b"heix" | b"hevc" | b"hevx" | b"mif1" | b"msf1"
    )
}

fn skip_id3v2_tag(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < 10 || &bytes[..3] != b"ID3" {
        return None;
    }
    if bytes[3] == 0xFF || bytes[4] == 0xFF {
        return None;
    }
    let size_bytes = &bytes[6..10];
    if size_bytes.iter().any(|&b| (b & 0x80) != 0) {
        return None;
    }
    let tag_size = (usize::from(size_bytes[0]) << 21)
        | (usize::from(size_bytes[1]) << 14)
        | (usize::from(size_bytes[2]) << 7)
        | usize::from(size_bytes[3]);
    let footer_len = if (bytes[5] & 0x10) != 0 { 10 } else { 0 };
    let payload_offset = 10usize.checked_add(tag_size)?.checked_add(footer_len)?;
    bytes.get(payload_offset..)
}

fn has_adts_aac_sync(bytes: &[u8]) -> bool {
    if bytes.len() < 7 {
        return false;
    }
    let b0 = bytes[0];
    let b1 = bytes[1];
    let b2 = bytes[2];
    let b3 = bytes[3];
    let b4 = bytes[4];
    let b5 = bytes[5];
    // 12-bit sync word 0xFFF, layer bits == 00 (mutually exclusive with MP3 layer != 00).
    if b0 != 0xFF || (b1 & 0xF6) != 0xF0 {
        return false;
    }
    let sample_rate_idx = (b2 >> 2) & 0x0F;
    if sample_rate_idx > 12 {
        return false;
    }
    let header_len = if (b1 & 0x01) != 0 { 7 } else { 9 };
    let frame_len = (usize::from(b3 & 0x03) << 11) | (usize::from(b4) << 3) | usize::from(b5 >> 5);
    frame_len >= header_len
}

fn has_mpeg_audio_sync(bytes: &[u8]) -> bool {
    if bytes.len() < 4 {
        return false;
    }
    // Check leading frame sync (11 set bits, valid MPEG version != 01, valid layer != 00,
    // valid bitrate index != 15, valid sample rate index != 3).
    let b0 = bytes[0];
    let b1 = bytes[1];
    let b2 = bytes[2];
    b0 == 0xFF
        && (b1 & 0xE0) == 0xE0
        && ((b1 >> 3) & 0x03) != 0x01
        && ((b1 >> 1) & 0x03) != 0x00
        && ((b2 >> 4) & 0x0F) != 0x0F
        && ((b2 >> 2) & 0x03) != 0x03
}

/// Convert a frame count and sample rate to whole milliseconds (clamped to `u32::MAX`).
#[inline]
pub(super) fn frames_to_duration_ms(frames: u64, sample_rate: u32) -> u32 {
    let ms = u128::from(frames)
        .saturating_mul(1000)
        .checked_div(u128::from(sample_rate))
        .unwrap_or(0);
    ms.min(u128::from(u32::MAX)) as u32
}
