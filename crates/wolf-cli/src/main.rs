#![forbid(unsafe_code)]
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::ExitCode;

use wolf_cli::{
    BootCorpusOptions, BootOptions, CorpusReport, DEFAULT_ENTER_GAMEPLAY_TICKS,
    DEFAULT_SYNTH_BGM_SECONDS, GameReport, InputScript, StressOptions, SynthGameOptions,
    audit_corpus_with_dxa_keys, audit_game_with_dxa_keys, boot_corpus_with_options, boot_game,
    build_synth_game_zip, format_audit_report_human, format_boot_corpus_report_human,
    format_boot_report_human, format_corpus_report_human, format_game_report_human,
    format_stress_corpus_report_human, format_stress_game_report_human,
    format_synth_game_report_human, inspect_corpus_with_dxa_keys, inspect_game_with_dxa_keys,
    parse_dump_ticks, parse_input_script, stress_corpus, stress_game,
};
use wolf_core::host::ExecutionMode;
use wolf_core::stuck::DEFAULT_STUCK_DETECT_TICKS;
use wolf_data::{ParseOptions, TextEncoding};

enum Command {
    InspectGame {
        path: PathBuf,
        encoding: TextEncoding,
    },
    InspectCorpus {
        dir: PathBuf,
        encoding: TextEncoding,
    },
    AuditGame {
        path: PathBuf,
        encoding: TextEncoding,
        check_invariants: bool,
    },
    AuditCorpus {
        dir: PathBuf,
        encoding: TextEncoding,
        check_invariants: bool,
    },
    StressGame {
        path: PathBuf,
        ticks: u64,
        mode: ExecutionMode,
        input_script: InputScript,
        fallback_font: Option<PathBuf>,
        save_dir: Option<PathBuf>,
        strict_flicker: bool,
        enter_gameplay: bool,
    },
    StressCorpus {
        dir: PathBuf,
        ticks: u64,
        mode: ExecutionMode,
        input_script: InputScript,
        fallback_font: Option<PathBuf>,
        strict_flicker: bool,
        enter_gameplay: bool,
    },
    BootGame {
        path: PathBuf,
        ticks: u64,
        mode: ExecutionMode,
        dump_frame: Option<PathBuf>,
        dump_dir: Option<PathBuf>,
        dump_ticks: BTreeSet<u64>,
        input_script: InputScript,
        fallback_font: Option<PathBuf>,
        save_dir: Option<PathBuf>,
        check_invariants: bool,
        enter_gameplay: bool,
        trace_waits: bool,
        stuck_ticks: u64,
        stuck_dump: Option<PathBuf>,
    },
    BootCorpus {
        dir: PathBuf,
        ticks: u64,
        mode: ExecutionMode,
        dump_dir: Option<PathBuf>,
        dump_ticks: BTreeSet<u64>,
        input_script: InputScript,
        fallback_font: Option<PathBuf>,
        check_invariants: bool,
        enter_gameplay: bool,
        trace_waits: bool,
        stuck_ticks: u64,
    },
    BuildSynthGame {
        output: PathBuf,
        bgm_seconds: u32,
    },
}

struct CliArgs {
    command: Command,
    json: bool,
    dxa_keys: Vec<String>,
}

struct ParsedFlags {
    target: Option<PathBuf>,
    json: bool,
    encoding: TextEncoding,
    ticks: u64,
    ticks_explicit: bool,
    mode: ExecutionMode,
    dump_frame: Option<PathBuf>,
    dump_dir: Option<PathBuf>,
    dump_ticks: BTreeSet<u64>,
    input_script: InputScript,
    fallback_font: Option<PathBuf>,
    save_dir: Option<PathBuf>,
    check_invariants: bool,
    stress_invariants: bool,
    enter_gameplay: bool,
    trace_waits: bool,
    stuck_ticks: u64,
    stuck_dump: Option<PathBuf>,
    dxa_keys: Vec<String>,
    output: Option<PathBuf>,
    bgm_seconds: Option<u32>,
}

impl Default for ParsedFlags {
    fn default() -> Self {
        Self {
            target: None,
            json: false,
            encoding: TextEncoding::Auto,
            ticks: 300,
            ticks_explicit: false,
            mode: ExecutionMode::Compat,
            dump_frame: None,
            dump_dir: None,
            dump_ticks: BTreeSet::new(),
            input_script: InputScript::default(),
            fallback_font: None,
            save_dir: None,
            check_invariants: false,
            stress_invariants: false,
            enter_gameplay: false,
            trace_waits: false,
            stuck_ticks: DEFAULT_STUCK_DETECT_TICKS,
            stuck_dump: None,
            dxa_keys: Vec::new(),
            output: None,
            bgm_seconds: None,
        }
    }
}

fn next_flag_value<I: Iterator<Item = String>>(iter: &mut I, flag: &str) -> Result<String, String> {
    iter.next()
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn parse_cli_flags<I: Iterator<Item = String>>(mut iter: I) -> Result<ParsedFlags, String> {
    let mut flags = ParsedFlags::default();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--json" => flags.json = true,
            "--check-invariants" => flags.check_invariants = true,
            "--stress-invariants" => flags.stress_invariants = true,
            "--enter-gameplay" => flags.enter_gameplay = true,
            "--trace-waits" => flags.trace_waits = true,
            "--stuck-ticks" => {
                let val = next_flag_value(&mut iter, "--stuck-ticks")?;
                flags.stuck_ticks = val
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --stuck-ticks value '{val}'"))?;
            }
            "--stuck-dump" => {
                flags.stuck_dump = Some(PathBuf::from(next_flag_value(&mut iter, "--stuck-dump")?));
            }
            "--encoding" => {
                flags.encoding = parse_encoding(&next_flag_value(&mut iter, "--encoding")?)?;
            }
            "--ticks" => {
                let val = next_flag_value(&mut iter, "--ticks")?;
                flags.ticks = val
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --ticks value '{val}'"))?;
                flags.ticks_explicit = true;
            }
            "--mode" => {
                flags.mode = parse_mode(&next_flag_value(&mut iter, "--mode")?)?;
            }
            "--dump-frame" => {
                flags.dump_frame = Some(PathBuf::from(next_flag_value(&mut iter, "--dump-frame")?));
            }
            "--dump-dir" => {
                flags.dump_dir = Some(PathBuf::from(next_flag_value(&mut iter, "--dump-dir")?));
            }
            "--dump-ticks" => {
                flags.dump_ticks = parse_dump_ticks(&next_flag_value(&mut iter, "--dump-ticks")?)?;
            }
            "--input-script" => {
                flags.input_script =
                    parse_input_script(&next_flag_value(&mut iter, "--input-script")?)?;
            }
            "--font" => {
                flags.fallback_font = Some(PathBuf::from(next_flag_value(&mut iter, "--font")?));
            }
            "--save-dir" => {
                flags.save_dir = Some(PathBuf::from(next_flag_value(&mut iter, "--save-dir")?));
            }
            "--dxa-key" => {
                let val = next_flag_value(&mut iter, "--dxa-key")?;
                if val.is_empty() {
                    return Err("--dxa-key must not be empty".to_owned());
                }
                flags.dxa_keys.push(val);
            }
            "-o" | "--output" => {
                flags.output = Some(PathBuf::from(next_flag_value(&mut iter, "--output")?));
            }
            "--bgm-seconds" => {
                let val = next_flag_value(&mut iter, "--bgm-seconds")?;
                let secs = val
                    .parse::<u32>()
                    .map_err(|_| format!("invalid --bgm-seconds value '{val}'"))?;
                if secs == 0 {
                    return Err("--bgm-seconds must be >= 1".to_owned());
                }
                flags.bgm_seconds = Some(secs);
            }
            "-h" | "--help" => return Err(usage()),
            other if other.starts_with('-') => {
                return Err(format!("unknown flag: {other}\n\n{}", usage()));
            }
            path => {
                if flags.target.is_some() {
                    return Err(format!("unexpected extra argument: {path}\n\n{}", usage()));
                }
                flags.target = Some(PathBuf::from(path));
            }
        }
    }

    if flags.enter_gameplay && !flags.ticks_explicit {
        flags.ticks = DEFAULT_ENTER_GAMEPLAY_TICKS;
    }

    Ok(flags)
}

fn build_command(subcmd: &str, path: PathBuf, flags: ParsedFlags) -> Result<Command, String> {
    let ParsedFlags {
        encoding,
        ticks,
        mode,
        dump_frame,
        dump_dir,
        dump_ticks,
        input_script,
        fallback_font,
        save_dir,
        check_invariants,
        stress_invariants,
        enter_gameplay,
        trace_waits,
        stuck_ticks,
        stuck_dump,
        bgm_seconds,
        ..
    } = flags;

    match subcmd {
        "build-synth-game" => Ok(Command::BuildSynthGame {
            output: path,
            bgm_seconds: bgm_seconds.unwrap_or(DEFAULT_SYNTH_BGM_SECONDS),
        }),
        "inspect-game" | "inspect-corpus" => {
            if check_invariants {
                return Err(
                    "--check-invariants is only supported for audit/boot/stress subcommands"
                        .to_owned(),
                );
            }
            if enter_gameplay {
                return Err(
                    "--enter-gameplay is only supported for boot/stress subcommands".to_owned(),
                );
            }
            if subcmd == "inspect-game" {
                Ok(Command::InspectGame { path, encoding })
            } else {
                Ok(Command::InspectCorpus {
                    dir: path,
                    encoding,
                })
            }
        }
        "audit-game" | "audit-corpus" => {
            if enter_gameplay {
                return Err(
                    "--enter-gameplay is only supported for boot/stress subcommands".to_owned(),
                );
            }
            if subcmd == "audit-game" {
                Ok(Command::AuditGame {
                    path,
                    encoding,
                    check_invariants,
                })
            } else {
                Ok(Command::AuditCorpus {
                    dir: path,
                    encoding,
                    check_invariants,
                })
            }
        }
        "stress-game" | "boot-game" if subcmd == "stress-game" || stress_invariants => {
            Ok(Command::StressGame {
                path,
                ticks,
                mode,
                input_script,
                fallback_font,
                save_dir,
                strict_flicker: check_invariants,
                enter_gameplay,
            })
        }
        "stress-corpus" | "boot-corpus" if subcmd == "stress-corpus" || stress_invariants => {
            if save_dir.is_some() {
                return Err("--save-dir is only supported for boot-game and stress-game".to_owned());
            }
            Ok(Command::StressCorpus {
                dir: path,
                ticks,
                mode,
                input_script,
                fallback_font,
                strict_flicker: check_invariants,
                enter_gameplay,
            })
        }
        "boot-game" => Ok(Command::BootGame {
            path,
            ticks,
            mode,
            dump_frame,
            dump_dir,
            dump_ticks,
            input_script,
            fallback_font,
            save_dir,
            check_invariants,
            enter_gameplay,
            trace_waits,
            stuck_ticks,
            stuck_dump,
        }),
        "boot-corpus" => {
            if save_dir.is_some() {
                return Err("--save-dir is only supported for boot-game".to_owned());
            }
            Ok(Command::BootCorpus {
                dir: path,
                ticks,
                mode,
                dump_dir,
                dump_ticks,
                input_script,
                fallback_font,
                check_invariants,
                enter_gameplay,
                trace_waits,
                stuck_ticks,
            })
        }
        other => Err(format!("unknown subcommand: {other}\n\n{}", usage())),
    }
}

fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<CliArgs, String> {
    let mut iter = args.into_iter().skip(1);
    let Some(subcmd) = iter.next() else {
        return Err(usage());
    };
    if subcmd == "-h" || subcmd == "--help" {
        return Err(usage());
    }

    let mut flags = parse_cli_flags(iter)?;
    let path = if subcmd == "build-synth-game" {
        flags
            .output
            .take()
            .or_else(|| flags.target.take())
            .ok_or_else(|| format!("missing --output <path.zip>\n\n{}", usage()))?
    } else {
        if flags.output.is_some() {
            return Err("--output is only supported for build-synth-game".to_owned());
        }
        if flags.bgm_seconds.is_some() {
            return Err("--bgm-seconds is only supported for build-synth-game".to_owned());
        }
        flags
            .target
            .take()
            .ok_or_else(|| format!("missing target path\n\n{}", usage()))?
    };
    let json = flags.json;
    let dxa_keys = std::mem::take(&mut flags.dxa_keys);
    let command = build_command(&subcmd, path, flags)?;

    Ok(CliArgs {
        command,
        json,
        dxa_keys,
    })
}

fn parse_encoding(s: &str) -> Result<TextEncoding, String> {
    match s.to_ascii_lowercase().as_str() {
        "auto" => Ok(TextEncoding::Auto),
        "utf8" | "utf-8" => Ok(TextEncoding::Utf8),
        "cp932" | "sjis" | "shift-jis" | "shift_jis" => Ok(TextEncoding::Cp932),
        "gbk" => Ok(TextEncoding::Gbk),
        "big5" => Ok(TextEncoding::Big5),
        "cp1252" | "windows-1252" => Ok(TextEncoding::Cp1252),
        other => Err(format!(
            "unsupported encoding '{other}' (expected auto, utf8, cp932, gbk, big5)"
        )),
    }
}

fn parse_mode(s: &str) -> Result<ExecutionMode, String> {
    match s.to_ascii_lowercase().as_str() {
        "strict" => Ok(ExecutionMode::Strict),
        "compat" => Ok(ExecutionMode::Compat),
        other => Err(format!(
            "unsupported mode '{other}' (expected strict or compat)"
        )),
    }
}

fn usage() -> String {
    "Usage:\n  \
     wolf-cli inspect-game <dir-or-zip> [--json] [--encoding auto|utf8|cp932|gbk|big5|cp1252] [--dxa-key <str>]\n  \
     wolf-cli inspect-corpus <dir-of-zips> [--json] [--encoding auto|utf8|cp932|gbk|big5|cp1252] [--dxa-key <str>]\n  \
     wolf-cli audit-game <dir-or-zip> [--check-invariants] [--json] [--encoding auto|utf8|cp932|gbk|big5|cp1252] [--dxa-key <str>]\n  \
     wolf-cli audit-corpus <dir-of-zips> [--check-invariants] [--json] [--encoding auto|utf8|cp932|gbk|big5|cp1252] [--dxa-key <str>]\n  \
     wolf-cli stress-game <dir-or-zip> [--ticks 300] [--mode strict|compat] [--enter-gameplay] [--input-script <tick:action:hold,...>] [--font <path.ttf>] [--save-dir <dir>] [--dxa-key <str>] [--check-invariants] [--json]\n  \
     wolf-cli stress-corpus <dir-of-zips> [--ticks 300] [--mode strict|compat] [--enter-gameplay] [--input-script <tick:action:hold,...>] [--font <path.ttf>] [--dxa-key <str>] [--check-invariants] [--json]\n  \
     wolf-cli boot-game <dir-or-zip> [--ticks 300] [--mode strict|compat] [--enter-gameplay] [--input-script <tick:action:hold,...>] [--dump-ticks <t1,t2,...>] [--dump-frame <path.png>] [--dump-dir <dir>] [--font <path.ttf>] [--save-dir <dir>] [--dxa-key <str>] [--trace-waits] [--stuck-ticks <N>] [--stuck-dump <path.json>] [--check-invariants] [--stress-invariants] [--json]\n  \
     wolf-cli boot-corpus <dir-of-zips> [--ticks 300] [--mode strict|compat] [--enter-gameplay] [--input-script <tick:action:hold,...>] [--dump-ticks <t1,t2,...>] [--dump-dir <dir>] [--font <path.ttf>] [--dxa-key <str>] [--trace-waits] [--stuck-ticks <N>] [--check-invariants] [--stress-invariants] [--json]\n  \
     wolf-cli build-synth-game --output <path.zip> [--bgm-seconds 4] [--json]\n\n\
     Modes:\n  \
     --mode compat (default): native-tolerant execution; degrades dangling DB/CE references and aggregates repeated diagnostics.\n  \
     --mode strict: zero-tolerance spec/CI mode; faults immediately on dangling references or unsupported paths."
        .to_owned()
}

fn handle_report_result<T: serde::Serialize>(
    result: Result<T, String>,
    json: bool,
    format_human: impl FnOnce(&T) -> String,
    is_ok: impl FnOnce(&T) -> bool,
) -> ExitCode {
    match result {
        Ok(report) => {
            if json {
                if !print_json(&report) {
                    return ExitCode::FAILURE;
                }
            } else {
                print!("{}", format_human(&report));
            }
            if is_ok(&report) {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn execute_command(args: CliArgs) -> ExitCode {
    let json = args.json;
    let dxa_keys = args.dxa_keys;
    match args.command {
        Command::InspectGame { path, encoding } => {
            let options = ParseOptions::with_encoding(encoding);
            handle_report_result(
                inspect_game_with_dxa_keys(&path, &options, &dxa_keys),
                json,
                format_game_report_human,
                GameReport::is_ok,
            )
        }
        Command::InspectCorpus { dir, encoding } => {
            let options = ParseOptions::with_encoding(encoding);
            handle_report_result(
                inspect_corpus_with_dxa_keys(&dir, &options, &dxa_keys),
                json,
                format_corpus_report_human,
                CorpusReport::is_ok,
            )
        }
        Command::AuditGame {
            path,
            encoding,
            check_invariants,
        } => run_audit_game(&path, encoding, &dxa_keys, json, check_invariants),
        Command::AuditCorpus {
            dir,
            encoding,
            check_invariants,
        } => run_audit_corpus(&dir, encoding, &dxa_keys, json, check_invariants),
        Command::StressGame {
            path,
            ticks,
            mode,
            input_script,
            fallback_font,
            save_dir,
            strict_flicker,
            enter_gameplay,
        } => {
            let opts = StressOptions {
                ticks,
                mode,
                input_script,
                fallback_font,
                save_dir,
                enter_gameplay,
                dxa_keys,
                ..StressOptions::default()
            };
            run_stress_game(&path, &opts, json, strict_flicker)
        }
        Command::StressCorpus {
            dir,
            ticks,
            mode,
            input_script,
            fallback_font,
            strict_flicker,
            enter_gameplay,
        } => {
            let opts = StressOptions {
                ticks,
                mode,
                input_script,
                fallback_font,
                enter_gameplay,
                dxa_keys,
                ..StressOptions::default()
            };
            run_stress_corpus(&dir, &opts, json, strict_flicker)
        }
        Command::BootGame {
            path,
            ticks,
            mode,
            dump_frame,
            dump_dir,
            dump_ticks,
            input_script,
            fallback_font,
            save_dir,
            check_invariants,
            enter_gameplay,
            trace_waits,
            stuck_ticks,
            stuck_dump,
        } => {
            let opts = BootOptions {
                ticks,
                mode,
                dump_frame,
                dump_dir,
                dump_ticks,
                input_script,
                fallback_font,
                save_dir,
                check_invariants,
                enter_gameplay,
                trace_waits,
                stuck_ticks,
                stuck_dump,
                dxa_keys,
            };
            run_boot_game(&path, &opts, json, check_invariants)
        }
        Command::BootCorpus {
            dir,
            ticks,
            mode,
            dump_dir,
            dump_ticks,
            input_script,
            fallback_font,
            check_invariants,
            enter_gameplay,
            trace_waits,
            stuck_ticks,
        } => {
            let opts = BootCorpusOptions {
                ticks,
                mode,
                dump_dir,
                dump_ticks,
                input_script,
                fallback_font,
                check_invariants,
                enter_gameplay,
                trace_waits,
                stuck_ticks,
                dxa_keys,
            };
            run_boot_corpus(&dir, &opts, json, check_invariants)
        }
        Command::BuildSynthGame {
            output,
            bgm_seconds,
        } => {
            let opts = SynthGameOptions { bgm_seconds };
            handle_report_result(
                build_synth_game_zip(&output, &opts),
                json,
                format_synth_game_report_human,
                |_| true,
            )
        }
    }
}

fn run_audit_game(
    path: &std::path::Path,
    encoding: TextEncoding,
    dxa_keys: &[String],
    json: bool,
    check_invariants: bool,
) -> ExitCode {
    let options = ParseOptions::with_encoding(encoding);
    handle_report_result(
        audit_game_with_dxa_keys(path, &options, dxa_keys),
        json,
        format_audit_report_human,
        |r| {
            if check_invariants {
                r.passed_invariants()
            } else {
                r.failures.is_empty()
            }
        },
    )
}

fn run_audit_corpus(
    dir: &std::path::Path,
    encoding: TextEncoding,
    dxa_keys: &[String],
    json: bool,
    check_invariants: bool,
) -> ExitCode {
    let options = ParseOptions::with_encoding(encoding);
    handle_report_result(
        audit_corpus_with_dxa_keys(dir, &options, dxa_keys),
        json,
        format_audit_report_human,
        |r| {
            if check_invariants {
                r.passed_invariants()
            } else {
                r.failures.is_empty()
            }
        },
    )
}

fn run_stress_game(
    path: &std::path::Path,
    opts: &StressOptions,
    json: bool,
    strict_flicker: bool,
) -> ExitCode {
    handle_report_result(
        stress_game(path, opts),
        json,
        format_stress_game_report_human,
        |r| r.passed() && (!strict_flicker || r.stress.passed_strict()),
    )
}

fn run_stress_corpus(
    dir: &std::path::Path,
    opts: &StressOptions,
    json: bool,
    strict_flicker: bool,
) -> ExitCode {
    handle_report_result(
        stress_corpus(dir, opts),
        json,
        format_stress_corpus_report_human,
        |r| {
            let hard_ok = !r.games.is_empty() && r.hard_ok_count == r.games.len();
            let strict_ok = !strict_flicker || r.strict_ok_count == r.games.len();
            hard_ok && strict_ok
        },
    )
}

fn run_boot_game(
    path: &std::path::Path,
    opts: &BootOptions,
    json: bool,
    check_invariants: bool,
) -> ExitCode {
    handle_report_result(boot_game(path, opts), json, format_boot_report_human, |r| {
        r.passed_gate(check_invariants)
    })
}

fn run_boot_corpus(
    dir: &std::path::Path,
    opts: &BootCorpusOptions,
    json: bool,
    check_invariants: bool,
) -> ExitCode {
    handle_report_result(
        boot_corpus_with_options(dir, opts),
        json,
        format_boot_corpus_report_human,
        |r| {
            let ticks_ok = r.full_ticks_ok_count == r.games.len() && !r.games.is_empty();
            let inv_ok = !check_invariants || r.invariants_ok_count == r.games.len();
            ticks_ok && inv_ok
        },
    )
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args()) {
        Ok(a) => a,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };
    execute_command(args)
}

fn print_json<T: serde::Serialize>(val: &T) -> bool {
    match serde_json::to_string_pretty(val) {
        Ok(s) => {
            println!("{s}");
            true
        }
        Err(e) => {
            eprintln!("JSON serialization error: {e}");
            false
        }
    }
}

#[cfg(test)]
#[path = "main_tests.rs"]
mod tests;
