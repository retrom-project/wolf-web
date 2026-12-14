use super::*;

fn make_clip(rate: u32, frames: &[[f32; 2]]) -> Arc<AudioClip> {
    Arc::new(AudioClip::from_stereo_frames(rate, frames).unwrap())
}

#[test]
fn gain_pan_and_group_scaling_match_wolf_balance() {
    let mut mixer = SoftwareMixer::new(8000).unwrap();
    let clip = make_clip(8000, &[[0.5, 1.0]; 8]);
    let voice = mixer
        .play(clip, PlayParams::bgm().with_gain(1.0).with_pan(89))
        .unwrap();

    let mut out = [0.0f32; 2];
    mixer.render_interleaved_f32(&mut out);
    let expected_left = 0.5 * (255.0 - 89.0) / 255.0;
    assert!((out[0] - expected_left).abs() < 1e-5);
    assert!((out[1] - 1.0).abs() < 1e-5);

    // Extreme left pan silences right channel without restarting voice.
    mixer.set_pan(voice, -999).unwrap();
    mixer.render_interleaved_f32(&mut out);
    assert!((out[0] - 0.5).abs() < 1e-5);
    assert!(out[1].abs() < 1e-6);

    // Extreme right pan silences left channel; group gain scales output.
    mixer.set_pan(voice, 999).unwrap();
    mixer.set_group_gain(AudioGroup::Bgm, 0.5).unwrap();
    mixer.render_interleaved_f32(&mut out);
    assert!(out[0].abs() < 1e-6);
    assert!((out[1] - 0.5).abs() < 1e-5);
}

#[test]
fn pitch_and_sample_rate_linear_interpolation() {
    let mut mixer = SoftwareMixer::new(16000).unwrap();
    // Source at 8000 Hz -> 0.5 source frames per output frame at pitch 1.0.
    let clip = make_clip(8000, &[[0.0, 0.0], [0.4, 0.8], [0.8, 0.4], [0.8, 0.4]]);
    mixer.play(clip, PlayParams::se()).unwrap();

    let mut out = [0.0f32; 8];
    mixer.render_interleaved_f32(&mut out);
    // Frame 0: pos 0.0 -> (0.0, 0.0)
    // Frame 1: pos 0.5 -> lerp(0, 1, 0.5) = (0.2, 0.4)
    // Frame 2: pos 1.0 -> (0.4, 0.8)
    // Frame 3: pos 1.5 -> lerp(1, 2, 0.5) = (0.6, 0.6)
    assert!((out[0] - 0.0).abs() < 1e-6);
    assert!((out[1] - 0.0).abs() < 1e-6);
    assert!((out[2] - 0.2).abs() < 1e-6);
    assert!((out[3] - 0.4).abs() < 1e-6);
    assert!((out[4] - 0.4).abs() < 1e-6);
    assert!((out[5] - 0.8).abs() < 1e-6);
    assert!((out[6] - 0.6).abs() < 1e-6);
    assert!((out[7] - 0.6).abs() < 1e-6);

    // Pitch 2.0 at matching rate skips every other frame.
    let mut fast_mixer = SoftwareMixer::new(8000).unwrap();
    let clip2 = make_clip(8000, &[[0.1, 0.1], [0.2, 0.2], [0.3, 0.3], [0.4, 0.4]]);
    fast_mixer
        .play(clip2, PlayParams::se().with_pitch(2.0))
        .unwrap();
    let mut fast_out = [0.0f32; 6];
    fast_mixer.render_interleaved_f32(&mut fast_out);
    assert!((fast_out[0] - 0.1).abs() < 1e-6);
    assert!((fast_out[2] - 0.3).abs() < 1e-6);
    assert_eq!(fast_out[4], 0.0); // voice ended after frame 2
    assert_eq!(fast_mixer.active_voice_count(), 0);
}

#[test]
fn loop_start_and_loop_length_preserve_intro_and_wrap_loop_region() {
    let mut mixer = SoftwareMixer::new(8000).unwrap();
    let clip = Arc::new(
        AudioClip::new(
            8000,
            vec![
                0.1, 0.1, // frame 0 (intro)
                0.2, 0.2, // frame 1 (loop start)
                0.3, 0.3, // frame 2
                0.4, 0.4, // frame 3 (loop end = 1 + 3 = 4)
                0.9, 0.9, // frame 4 (tail beyond loop_length, never reached while looping)
            ],
            Some(1),
            Some(3),
        )
        .unwrap(),
    );
    let id = mixer.play(clip, PlayParams::bgm()).unwrap();
    let mut out = [0.0f32; 16]; // 8 stereo frames
    mixer.render_interleaved_f32(&mut out);
    let left: Vec<f32> = out.as_chunks::<2>().0.iter().map(|f| f[0]).collect();
    let expected = [0.1, 0.2, 0.3, 0.4, 0.2, 0.3, 0.4, 0.2];
    for (a, b) in left.iter().zip(expected.iter()) {
        assert!((a - b).abs() < 1e-6, "got {left:?}, expected {expected:?}");
    }
    assert!(mixer.is_voice_active(id));
}

#[test]
fn fade_in_and_fade_out_envelopes_work_smoothly() {
    let mut mixer = SoftwareMixer::new(8000).unwrap();
    let clip = make_clip(8000, &[[1.0, 1.0]; 32]);
    // 4-frame fade-in: 4 / 8000 = 0.0005 s
    let id = mixer
        .play(
            clip,
            PlayParams::bgm().with_gain(0.8).with_fade_in(4.0 / 8000.0),
        )
        .unwrap();
    let mut out = [0.0f32; 12]; // 6 frames
    mixer.render_interleaved_f32(&mut out);
    let left: Vec<f32> = out.as_chunks::<2>().0.iter().map(|f| f[0]).collect();
    assert!((left[0] - 0.0).abs() < 1e-5);
    assert!((left[1] - 0.2).abs() < 1e-5);
    assert!((left[2] - 0.4).abs() < 1e-5);
    assert!((left[3] - 0.6).abs() < 1e-5);
    assert!((left[4] - 0.8).abs() < 1e-5);
    assert!((left[5] - 0.8).abs() < 1e-5);

    // 4-frame fade-out with automatic stop
    mixer.fade_out_voice(id, 4.0 / 8000.0).unwrap();
    let mut out2 = [0.0f32; 12];
    mixer.render_interleaved_f32(&mut out2);
    let left2: Vec<f32> = out2.as_chunks::<2>().0.iter().map(|f| f[0]).collect();
    assert!((left2[0] - 0.8).abs() < 1e-5);
    assert!((left2[1] - 0.6).abs() < 1e-5);
    assert!((left2[2] - 0.4).abs() < 1e-5);
    assert!((left2[3] - 0.2).abs() < 1e-5);
    assert!((left2[4] - 0.0).abs() < 1e-5);
    assert!(!mixer.is_voice_active(id));
}

#[test]
fn voice_limit_and_group_stop_are_enforced() {
    let mut mixer = SoftwareMixer::with_max_voices(8000, 2).unwrap();
    let clip = make_clip(8000, &[[0.25, 0.25]; 8]);
    let _v1 = mixer.play(clip.clone(), PlayParams::bgm()).unwrap();
    let _v2 = mixer.play(clip.clone(), PlayParams::se()).unwrap();
    assert!(matches!(
        mixer.play(clip.clone(), PlayParams::bgs()),
        Err(MediaError::VoiceLimitExceeded(2))
    ));
    mixer.stop_group(AudioGroup::Se);
    assert_eq!(mixer.active_voice_count(), 1);
    let _v3 = mixer.play(clip, PlayParams::bgs()).unwrap();
    assert_eq!(mixer.active_voice_count(), 2);
}

#[test]
fn attached_midi_synth_mixes_into_output() {
    struct ConstMidi(f32);
    impl MidiSynth for ConstMidi {
        fn load_smf(&mut self, _: &[u8], _: bool) -> Result<(), MediaError> {
            Ok(())
        }
        fn stop(&mut self) {}
        fn set_paused(&mut self, _: bool) {}
        fn set_gain(&mut self, _: f32) {}
        fn set_pan(&mut self, _: i16) {}
        fn set_tempo_scale(&mut self, _: f32) {}
        fn is_playing(&self) -> bool {
            true
        }
        fn render_interleaved_f32(&mut self, _: u32, output: &mut [f32]) {
            output.fill(self.0);
        }
    }

    let mut mixer = SoftwareMixer::new(44100).unwrap();
    let clip = make_clip(44100, &[[0.25, -0.25]; 4]);
    mixer.play(clip, PlayParams::se()).unwrap();
    mixer.set_midi_synth(Some(Box::new(ConstMidi(0.5))));
    let mut out = [0.0f32; 4];
    mixer.render_interleaved_f32(&mut out);
    assert!((out[0] - 0.75).abs() < 1e-6);
    assert!((out[1] - 0.25).abs() < 1e-6);
}
