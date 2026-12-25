use super::input::{InputHoldCounts, InputSampleContext, sample_input_123_ctx};
use super::picture_cmd::exec_picture_command;
use super::*;
use crate::arithmetic::DatabaseAddress;
use crate::audio::AudioController;
use crate::host::{
    AssetHost, Diagnostic, DiagnosticSeverity, ExecutionMode, HostError, InputPolicy, InputState,
    SaveStore, TextMetricsProvider,
};
use crate::picture::PictureManager;
use crate::scene::MapScene;
use crate::world::{VarContext, WorldState};
use std::collections::BTreeMap;
use wolf_data::{
    CommonCondition, CommonEvent, CommonMetadata, CommonTail, RawCommand, Span, TextEncoding,
    WolfString,
};

fn sample_input_123(
    flags: i32,
    key_filter: i32,
    input: &InputState,
    prev: &InputState,
    policy: InputPolicy,
    waiting: bool,
    sys38: i32,
) -> i32 {
    sample_input_123_with_holds(
        flags, key_filter, input, prev, policy, waiting, sys38, [0; 3],
    )
}

fn sample_input_123_with_holds(
    flags: i32,
    key_filter: i32,
    input: &InputState,
    prev: &InputState,
    policy: InputPolicy,
    waiting: bool,
    sys38: i32,
    mouse_hold_ticks: [u32; 3],
) -> i32 {
    static EMPTY_KEYS: BTreeMap<u8, u32> = BTreeMap::new();
    let zero_pad = [0u32; 20];
    let zero_btn = [0u32; 3];
    let zero_dir = [0u32; 8];
    sample_input_123_with_all_holds(
        flags,
        key_filter,
        input,
        prev,
        policy,
        waiting,
        sys38,
        InputHoldCounts {
            mouse: &mouse_hold_ticks,
            keys: &EMPTY_KEYS,
            pad: &zero_pad,
            logical_btn: &zero_btn,
            logical_dir: &zero_dir,
            pov_dir: &zero_dir,
        },
    )
}

fn sample_input_123_with_all_holds(
    flags: i32,
    key_filter: i32,
    input: &InputState,
    prev: &InputState,
    policy: InputPolicy,
    waiting: bool,
    sys38: i32,
    holds: InputHoldCounts<'_>,
) -> i32 {
    sample_input_123_ctx(
        flags,
        key_filter,
        InputSampleContext {
            input,
            prev,
            policy,
            waiting,
            sys38,
            viewport: None,
            holds,
        },
    )
}

fn ws(s: &str) -> WolfString {
    WolfString {
        span: Span::new(0, 0),
        raw: s.as_bytes().to_vec(),
        text: s.to_owned(),
        encoding: TextEncoding::Utf8,
    }
}

fn cmd(opcode: u32, args: Vec<i32>, indent: u8, strings: Vec<&str>) -> RawCommand {
    RawCommand {
        span: Span::new(0, 0),
        opcode,
        args,
        indent,
        strings: strings.into_iter().map(ws).collect(),
        terminator: 0,
        movement: None,
        extension: None,
    }
}

fn common_event(
    id: u32,
    name: &str,
    cond_flags: u8,
    lhs: i32,
    rhs: i32,
    commands: Vec<RawCommand>,
    return_var: Option<i32>,
) -> CommonEvent {
    CommonEvent {
        span: Span::new(0, 0),
        id,
        unknown1: 0,
        unknown2: [0; 7],
        condition: CommonCondition {
            flags: cond_flags,
            encoded_lhs: lhs,
            raw_rhs: rhs,
            remaining: [0, 0],
        },
        name: ws(name),
        commands,
        metadata: CommonMetadata {
            unknown11: ws(""),
            description: ws(""),
            arg_names: vec![],
            arg_special_types: vec![],
            arg_choice_strings: vec![],
            arg_choice_values: vec![],
            unknown7: vec![],
            local_names: vec![],
            section_tail_marker: 0x91,
            unknown9: None,
            tail_marker: 0x92,
            tail: return_var.map(|rv| CommonTail {
                label: ws("ret"),
                return_var: rv,
            }),
        },
    }
}

mod suite_01;
mod suite_02;
mod suite_03;
mod suite_04;
mod suite_05;
mod suite_06;
mod suite_07;
mod suite_08;
mod suite_09;
mod suite_10;
