use super::audio::audio_extension_hint;
use super::text_raster::{TextOverlayRasterCtx, rasterize_dynamic_text_overlay};
use super::*;
use wolf_core::engine::EngineConfig;
use wolf_core::host::{
    AudioBus, AudioCommand, ExecutionMode, SaveStore, TextMeasureStyle, TextMetricsProvider,
};
use wolf_core::render_scene::{
    BlendMode, DrawQuad, DynamicTextOverlay, DynamicTextRunKind, QuadGeometry, RenderLayer,
    ScreenMaskOp, UvRect,
};
use wolf_media::{
    FontSelector, MediaError, RgbaImage, decode_image, encode_png, parse_midi_header,
};
use wolf_vfs::{MemorySource, MountPriority, RandomAccessSource};

fn make_wav_bytes(sample_rate: u32, samples: &[i16]) -> Vec<u8> {
    let mut data = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        data.extend_from_slice(&s.to_le_bytes());
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((36 + data.len()) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&data);
    out
}

fn build_minimal_ttf(ch: char) -> Vec<u8> {
    let codepoint = u16::try_from(ch as u32).unwrap();
    let mut head = vec![0u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000u16.to_be_bytes());
    head[38..40].copy_from_slice(&(-200i16).to_be_bytes());
    head[40..42].copy_from_slice(&700i16.to_be_bytes());
    head[42..44].copy_from_slice(&800i16.to_be_bytes());
    head[50..52].copy_from_slice(&1i16.to_be_bytes());

    let mut hhea = vec![0u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hhea[4..6].copy_from_slice(&800i16.to_be_bytes());
    hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes());
    hhea[10..12].copy_from_slice(&700u16.to_be_bytes());
    hhea[34..36].copy_from_slice(&3u16.to_be_bytes());

    let mut maxp = vec![0u8; 32];
    maxp[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    maxp[4..6].copy_from_slice(&3u16.to_be_bytes());
    maxp[6..8].copy_from_slice(&4u16.to_be_bytes());
    maxp[8..10].copy_from_slice(&1u16.to_be_bytes());

    let mut hmtx = Vec::new();
    for &(adv, lsb) in &[(600u16, 0i16), (400u16, 0i16), (700u16, 100i16)] {
        hmtx.extend_from_slice(&adv.to_be_bytes());
        hmtx.extend_from_slice(&lsb.to_be_bytes());
    }

    let mut g2 = Vec::new();
    g2.extend_from_slice(&1i16.to_be_bytes());
    g2.extend_from_slice(&100i16.to_be_bytes());
    g2.extend_from_slice(&0i16.to_be_bytes());
    g2.extend_from_slice(&600i16.to_be_bytes());
    g2.extend_from_slice(&700i16.to_be_bytes());
    g2.extend_from_slice(&3u16.to_be_bytes());
    g2.extend_from_slice(&0u16.to_be_bytes());
    g2.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
    for dx in [100i16, 0, 500, 0] {
        g2.extend_from_slice(&dx.to_be_bytes());
    }
    for dy in [0i16, 700, 0, -700] {
        g2.extend_from_slice(&dy.to_be_bytes());
    }
    while !g2.len().is_multiple_of(4) {
        g2.push(0);
    }

    let mut loca = Vec::new();
    for off in [0u32, 0, 0, g2.len() as u32] {
        loca.extend_from_slice(&off.to_be_bytes());
    }

    let entries = [(0x0020u16, 1u16), (codepoint, 2u16)];
    let mut f4 = Vec::new();
    f4.extend_from_slice(&4u16.to_be_bytes());
    let len_pos = f4.len();
    f4.extend_from_slice(&0u16.to_be_bytes());
    f4.extend_from_slice(&0u16.to_be_bytes());
    f4.extend_from_slice(&6u16.to_be_bytes());
    f4.extend_from_slice(&4u16.to_be_bytes());
    f4.extend_from_slice(&1u16.to_be_bytes());
    f4.extend_from_slice(&2u16.to_be_bytes());
    for &(cp, _) in &entries {
        f4.extend_from_slice(&cp.to_be_bytes());
    }
    f4.extend_from_slice(&0xFFFFu16.to_be_bytes());
    f4.extend_from_slice(&0u16.to_be_bytes());
    for &(cp, _) in &entries {
        f4.extend_from_slice(&cp.to_be_bytes());
    }
    f4.extend_from_slice(&0xFFFFu16.to_be_bytes());
    for &(cp, gid) in &entries {
        f4.extend_from_slice(&(gid.wrapping_sub(cp) as i16).to_be_bytes());
    }
    f4.extend_from_slice(&1i16.to_be_bytes());
    for _ in 0..3 {
        f4.extend_from_slice(&0u16.to_be_bytes());
    }
    let f4_len = f4.len() as u16;
    f4[len_pos..len_pos + 2].copy_from_slice(&f4_len.to_be_bytes());

    let mut cmap = Vec::new();
    cmap.extend_from_slice(&0u16.to_be_bytes());
    cmap.extend_from_slice(&1u16.to_be_bytes());
    cmap.extend_from_slice(&3u16.to_be_bytes());
    cmap.extend_from_slice(&1u16.to_be_bytes());
    cmap.extend_from_slice(&12u32.to_be_bytes());
    cmap.extend_from_slice(&f4);

    let mut tables = vec![
        (*b"cmap", cmap),
        (*b"glyf", g2),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"loca", loca),
        (*b"maxp", maxp),
    ];
    tables.sort_by_key(|(tag, _)| *tag);

    let mut cursor = 12 + tables.len() * 16;
    let mut records = Vec::new();
    let mut payloads = Vec::new();
    for (tag, data) in &tables {
        while !cursor.is_multiple_of(4) {
            payloads.push(0);
            cursor += 1;
        }
        let mut sum = 0u32;
        for chunk in data.chunks(4) {
            let mut b = [0u8; 4];
            b[..chunk.len()].copy_from_slice(chunk);
            sum = sum.wrapping_add(u32::from_be_bytes(b));
        }
        records.push((*tag, sum, cursor as u32, data.len() as u32));
        payloads.extend_from_slice(data);
        cursor += data.len();
    }

    let mut out = Vec::with_capacity(cursor);
    out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    out.extend_from_slice(&(records.len() as u16).to_be_bytes());
    out.extend_from_slice(&64u16.to_be_bytes());
    out.extend_from_slice(&2u16.to_be_bytes());
    out.extend_from_slice(&((records.len() as u16) * 16 - 64).to_be_bytes());
    for (tag, sum, off, len) in records {
        out.extend_from_slice(&tag);
        out.extend_from_slice(&sum.to_be_bytes());
        out.extend_from_slice(&off.to_be_bytes());
        out.extend_from_slice(&len.to_be_bytes());
    }
    out.extend_from_slice(&payloads);
    out
}

#[derive(Debug, Default)]
struct MidiSpyState {
    load_count: usize,
    stop_count: usize,
    playing: bool,
    looping: bool,
    gain: f32,
    pan: i16,
    tempo_scale: f32,
}

struct RecordingMidiSynth {
    state: Arc<std::sync::Mutex<MidiSpyState>>,
}

impl wolf_media::MidiSynth for RecordingMidiSynth {
    fn load_smf(&mut self, smf_bytes: &[u8], looping: bool) -> Result<(), MediaError> {
        let _ = parse_midi_header(smf_bytes)?;
        let mut st = self.state.lock().unwrap();
        st.load_count += 1;
        st.playing = true;
        st.looping = looping;
        Ok(())
    }

    fn stop(&mut self) {
        let mut st = self.state.lock().unwrap();
        if st.playing {
            st.stop_count += 1;
        }
        st.playing = false;
    }

    fn set_paused(&mut self, _paused: bool) {}

    fn set_gain(&mut self, gain: f32) {
        self.state.lock().unwrap().gain = gain;
    }

    fn set_pan(&mut self, pan: i16) {
        self.state.lock().unwrap().pan = pan;
    }

    fn set_tempo_scale(&mut self, scale: f32) {
        self.state.lock().unwrap().tempo_scale = scale;
    }

    fn is_playing(&self) -> bool {
        self.state.lock().unwrap().playing
    }

    fn render_interleaved_f32(&mut self, _sample_rate: u32, output: &mut [f32]) {
        output.fill(0.0);
    }
}

fn make_minimal_smf() -> Vec<u8> {
    let mut smf = Vec::new();
    smf.extend_from_slice(b"MThd");
    smf.extend_from_slice(&6u32.to_be_bytes());
    smf.extend_from_slice(&0u16.to_be_bytes()); // format 0
    smf.extend_from_slice(&1u16.to_be_bytes()); // 1 track
    smf.extend_from_slice(&480u16.to_be_bytes()); // 480 TPQN
    smf.extend_from_slice(b"MTrk");
    smf.extend_from_slice(&4u32.to_be_bytes());
    smf.extend_from_slice(&[0x00, 0xFF, 0x2F, 0x00]); // end of track
    smf
}

fn build_synthetic_sf2() -> Vec<u8> {
    fn chunk(id: [u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + data.len() + (data.len() & 1));
        out.extend_from_slice(&id);
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
        if data.len() & 1 == 1 {
            out.push(0);
        }
        out
    }
    fn list(kind: [u8; 4], chunks: &[Vec<u8>]) -> Vec<u8> {
        let mut body = kind.to_vec();
        for c in chunks {
            body.extend_from_slice(c);
        }
        chunk(*b"LIST", &body)
    }
    fn fixed_name(s: &str) -> [u8; 20] {
        let mut buf = [0u8; 20];
        let n = s.len().min(19);
        buf[..n].copy_from_slice(&s.as_bytes()[..n]);
        buf
    }
    let info = list(
        *b"INFO",
        &[
            chunk(*b"ifil", &[2, 0, 1, 0]),
            chunk(*b"isng", b"EMU8000\0"),
            chunk(*b"INAM", b"TestSine\0\0"),
        ],
    );
    let mut smpl_bytes = Vec::with_capacity(1024 * 2);
    for i in 0..1024u32 {
        let phase = 2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 22050.0;
        let val = (phase.sin() * 24000.0).round() as i16;
        smpl_bytes.extend_from_slice(&val.to_le_bytes());
    }
    let sdta = list(*b"sdta", &[chunk(*b"smpl", &smpl_bytes)]);
    let mut phdr = Vec::new();
    phdr.extend_from_slice(&fixed_name("TestPiano"));
    phdr.extend_from_slice(&0u16.to_le_bytes());
    phdr.extend_from_slice(&0u16.to_le_bytes());
    phdr.extend_from_slice(&0u16.to_le_bytes());
    phdr.extend_from_slice(&[0u8; 12]);
    phdr.extend_from_slice(&fixed_name("EOP"));
    phdr.extend_from_slice(&0u16.to_le_bytes());
    phdr.extend_from_slice(&0u16.to_le_bytes());
    phdr.extend_from_slice(&1u16.to_le_bytes());
    phdr.extend_from_slice(&[0u8; 12]);
    let mut pbag = Vec::new();
    pbag.extend_from_slice(&0u16.to_le_bytes());
    pbag.extend_from_slice(&0u16.to_le_bytes());
    pbag.extend_from_slice(&1u16.to_le_bytes());
    pbag.extend_from_slice(&0u16.to_le_bytes());
    let pmod = vec![0u8; 10];
    let mut pgen = Vec::new();
    pgen.extend_from_slice(&41u16.to_le_bytes());
    pgen.extend_from_slice(&0u16.to_le_bytes());
    pgen.extend_from_slice(&0u32.to_le_bytes());
    let mut inst = Vec::new();
    inst.extend_from_slice(&fixed_name("SineInst"));
    inst.extend_from_slice(&0u16.to_le_bytes());
    inst.extend_from_slice(&fixed_name("EOI"));
    inst.extend_from_slice(&1u16.to_le_bytes());
    let mut ibag = Vec::new();
    ibag.extend_from_slice(&0u16.to_le_bytes());
    ibag.extend_from_slice(&0u16.to_le_bytes());
    ibag.extend_from_slice(&2u16.to_le_bytes());
    ibag.extend_from_slice(&0u16.to_le_bytes());
    let imod = vec![0u8; 10];
    let mut igen = Vec::new();
    igen.extend_from_slice(&54u16.to_le_bytes());
    igen.extend_from_slice(&1u16.to_le_bytes());
    igen.extend_from_slice(&53u16.to_le_bytes());
    igen.extend_from_slice(&0u16.to_le_bytes());
    igen.extend_from_slice(&0u32.to_le_bytes());
    let mut shdr = Vec::new();
    shdr.extend_from_slice(&fixed_name("Sine440"));
    shdr.extend_from_slice(&0u32.to_le_bytes());
    shdr.extend_from_slice(&1000u32.to_le_bytes());
    shdr.extend_from_slice(&0u32.to_le_bytes());
    shdr.extend_from_slice(&500u32.to_le_bytes());
    shdr.extend_from_slice(&22050u32.to_le_bytes());
    shdr.push(69);
    shdr.push(0);
    shdr.extend_from_slice(&0u16.to_le_bytes());
    shdr.extend_from_slice(&1u16.to_le_bytes());
    shdr.extend_from_slice(&fixed_name("EOS"));
    shdr.extend_from_slice(&[0u8; 26]);
    let pdta = list(
        *b"pdta",
        &[
            chunk(*b"phdr", &phdr),
            chunk(*b"pbag", &pbag),
            chunk(*b"pmod", &pmod),
            chunk(*b"pgen", &pgen),
            chunk(*b"inst", &inst),
            chunk(*b"ibag", &ibag),
            chunk(*b"imod", &imod),
            chunk(*b"igen", &igen),
            chunk(*b"shdr", &shdr),
        ],
    );
    let mut sfbk = b"sfbk".to_vec();
    sfbk.extend_from_slice(&info);
    sfbk.extend_from_slice(&sdta);
    sfbk.extend_from_slice(&pdta);
    chunk(*b"RIFF", &sfbk)
}

fn build_note_smf() -> Vec<u8> {
    let track = [
        0x00, 0xC0, 0x00, // Program Change ch 0 -> 0
        0x00, 0x90, 69, 100, // Note On A4
        0x81, 0x70, 0x80, 69, 0, // Note Off A4
        0x00, 0xFF, 0x2F, 0x00, // End of Track
    ];
    let mut smf = Vec::new();
    smf.extend_from_slice(b"MThd");
    smf.extend_from_slice(&6u32.to_be_bytes());
    smf.extend_from_slice(&0u16.to_be_bytes());
    smf.extend_from_slice(&1u16.to_be_bytes());
    smf.extend_from_slice(&480u16.to_be_bytes());
    smf.extend_from_slice(b"MTrk");
    smf.extend_from_slice(&(track.len() as u32).to_be_bytes());
    smf.extend_from_slice(&track);
    smf
}

fn make_mono_8bit_wav_bytes(sample_rate: u32, frames: usize) -> Vec<u8> {
    let mut pcm = Vec::with_capacity(frames);
    for i in 0..frames {
        let phase = 2.0 * std::f32::consts::PI * 440.0 * (i as f32) / (sample_rate as f32);
        pcm.push((128.0 + phase.sin() * 90.0).round() as u8);
    }
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((36 + pcm.len()) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // block align
    out.extend_from_slice(&8u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    out.extend_from_slice(&pcm);
    out
}

mod suite_01;
mod suite_02;
mod suite_03;
mod suite_04;
mod text_hook_tests;
