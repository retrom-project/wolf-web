use super::*;

fn box_wrap(kind: [u8; 4], payload: &[u8]) -> Vec<u8> {
    let len = (8 + payload.len()) as u32;
    let mut out = Vec::with_capacity(len as usize);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&kind);
    out.extend_from_slice(payload);
    out
}

#[test]
fn detects_video_paths_and_loop_names() {
    assert!(is_video_picture_path("Movie/intro.mp4"));
    assert!(is_video_picture_path("Picture/TITLE_LOOP.MP4"));
    assert!(is_video_picture_path("Data/Video/op.webm"));
    assert!(is_video_picture_path("clip.ogv"));
    assert!(!is_video_picture_path("Picture/hero.png"));
    assert!(!is_video_picture_path("<SCREENSHOT>"));
    assert!(!is_video_picture_path(""));

    assert!(is_looping_video_name("Movie/bg_loop.mp4"));
    assert!(is_looping_video_name("Movie/bg_LOOP.mp4"));
    assert!(!is_looping_video_name("Movie/bg_Loop.mp4"));
    assert!(!is_looping_video_name("Movie/intro.mp4"));
}

#[test]
fn probes_mp4_tkhd_dimensions() {
    let mut tkhd = vec![0u8; 84];
    tkhd[0] = 0; // version 0
    tkhd[76..80].copy_from_slice(&(640u32 << 16).to_be_bytes());
    tkhd[80..84].copy_from_slice(&(360u32 << 16).to_be_bytes());
    let trak = box_wrap(*b"trak", &box_wrap(*b"tkhd", &tkhd));
    let moov = box_wrap(*b"moov", &trak);
    let mut mp4 = box_wrap(*b"ftyp", b"isom\x00\x00\x02\x00isom");
    mp4.extend_from_slice(&moov);
    assert_eq!(probe_video_dimensions(&mp4), Some([640, 360]));
}

#[test]
fn probes_webm_ebml_dimensions() {
    // EBML header + Segment -> Tracks -> TrackEntry -> Video(PixelWidth=320, PixelHeight=240)
    let mut video_payload = Vec::new();
    video_payload.extend_from_slice(&[0xB0, 0x82, 0x01, 0x40]); // PixelWidth = 320
    video_payload.extend_from_slice(&[0xBA, 0x81, 0xF0]); // PixelHeight = 240
    let mut video_el = vec![0xE0, 0x80 | (video_payload.len() as u8)];
    video_el.extend_from_slice(&video_payload);
    let mut track_entry = vec![0xAE, 0x80 | (video_el.len() as u8)];
    track_entry.extend_from_slice(&video_el);
    let mut tracks = vec![0x16, 0x54, 0xAE, 0x6B, 0x80 | (track_entry.len() as u8)];
    tracks.extend_from_slice(&track_entry);
    let mut seg = vec![0x18, 0x53, 0x80, 0x67, 0x80 | (tracks.len() as u8)];
    seg.extend_from_slice(&tracks);
    let mut webm = vec![0x1A, 0x45, 0xDF, 0xA3, 0x80]; // empty EBML header
    webm.extend_from_slice(&seg);
    assert_eq!(probe_video_dimensions(&webm), Some([320, 240]));
}

#[test]
fn probes_ogg_theora_and_avi_dimensions() {
    let mut ogv = b"OggS\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x01\x16".to_vec();
    let mut theora = vec![0u8; 22];
    theora[0..7].copy_from_slice(b"\x80theora");
    theora[14..17].copy_from_slice(&[0x00, 0x03, 0x20]); // 800
    theora[17..20].copy_from_slice(&[0x00, 0x02, 0x58]); // 600
    ogv.extend_from_slice(&theora);
    assert_eq!(probe_video_dimensions(&ogv), Some([800, 600]));

    let mut avi = b"RIFF\x40\x00\x00\x00AVI LIST\x38\x00\x00\x00hdrlavih\x38\x00\x00\x00".to_vec();
    avi.extend_from_slice(&[0u8; 32]);
    avi.extend_from_slice(&480u32.to_le_bytes());
    avi.extend_from_slice(&270u32.to_le_bytes());
    assert_eq!(probe_video_dimensions(&avi), Some([480, 270]));
}
