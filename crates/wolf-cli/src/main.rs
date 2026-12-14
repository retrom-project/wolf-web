#![forbid(unsafe_code)]
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::ExitCode;

use wolf_cli::{
    BootCorpusOptions, BootOptions, DEFAULT_ENTER_GAMEPLAY_TICKS, InputScript, StressOptions,
    audit_corpus_with_dxa_keys, audit_game_with_dxa_keys, boot_corpus_with_options, boot_game,
    format_audit_report_human, format_boot_corpus_report_human, format_boot_report_human,
    format_corpus_report_human, format_game_report_human, format_stress_corpus_report_human,
    format_stress_game_report_human, inspect_corpus_with_dxa_keys, inspect_game_with_dxa_keys,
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
}

struct CliArgs {
    command: Command,
    json: bool,
    dxa_keys: Vec<String>,
}

fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<CliArgs, String> {
    let mut iter = args.into_iter().skip(1);
    let Some(subcmd) = iter.next() else {
        return Err(usage());
    };
    if subcmd == "-h" || subcmd == "--help" {
        return Err(usage());
    }

    let mut target: Option<PathBuf> = None;
    let mut json = false;
    let mut encoding = TextEncoding::Auto;
    let mut ticks: u64 = 300;
    let mut ticks_explicit = false;
    let mut mode = ExecutionMode::Compat;
    let mut dump_frame: Option<PathBuf> = None;
    let mut dump_dir: Option<PathBuf> = None;
    let mut dump_ticks: BTreeSet<u64> = BTreeSet::new();
    let mut input_script = InputScript::default();
    let mut fallback_font: Option<PathBuf> = None;
    let mut save_dir: Option<PathBuf> = None;
    let mut check_invariants = false;
    let mut stress_invariants = false;
    let mut enter_gameplay = false;
    let mut trace_waits = false;
    let mut stuck_ticks: u64 = DEFAULT_STUCK_DETECT_TICKS;
    let mut stuck_dump: Option<PathBuf> = None;
    let mut dxa_keys: Vec<String> = Vec::new();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--json" => json = true,
            "--check-invariants" => check_invariants = true,
            "--stress-invariants" => stress_invariants = true,
            "--enter-gameplay" => enter_gameplay = true,
            "--trace-waits" => trace_waits = true,
            "--stuck-ticks" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "missing value for --stuck-ticks".to_owned())?;
                stuck_ticks = val
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --stuck-ticks value '{val}'"))?;
            }
            "--stuck-dump" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "missing value for --stuck-dump".to_owned())?;
                stuck_dump = Some(PathBuf::from(val));
            }
            "--encoding" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "missing value for --encoding".to_owned())?;
                encoding = parse_encoding(&val)?;
            }
            "--ticks" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "missing value for --ticks".to_owned())?;
                ticks = val
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --ticks value '{val}'"))?;
                ticks_explicit = true;
            }
            "--mode" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "missing value for --mode".to_owned())?;
                mode = parse_mode(&val)?;
            }
            "--dump-frame" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "missing value for --dump-frame".to_owned())?;
                dump_frame = Some(PathBuf::from(val));
            }
            "--dump-dir" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "missing value for --dump-dir".to_owned())?;
                dump_dir = Some(PathBuf::from(val));
            }
            "--dump-ticks" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "missing value for --dump-ticks".to_owned())?;
                dump_ticks = parse_dump_ticks(&val)?;
            }
            "--input-script" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "missing value for --input-script".to_owned())?;
                input_script = parse_input_script(&val)?;
            }
            "--font" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "missing value for --font".to_owned())?;
                fallback_font = Some(PathBuf::from(val));
            }
            "--save-dir" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "missing value for --save-dir".to_owned())?;
                save_dir = Some(PathBuf::from(val));
            }
            "--dxa-key" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "missing value for --dxa-key".to_owned())?;
                if val.is_empty() {
                    return Err("--dxa-key must not be empty".to_owned());
                }
                dxa_keys.push(val);
            }
            "-h" | "--help" => return Err(usage()),
            other if other.starts_with('-') => {
                return Err(format!("unknown flag: {other}\n\n{}", usage()));
            }
            path => {
                if target.is_some() {
                    return Err(format!("unexpected extra argument: {path}\n\n{}", usage()));
                }
                target = Some(PathBuf::from(path));
            }
        }
    }

    if enter_gameplay && !ticks_explicit {
        ticks = DEFAULT_ENTER_GAMEPLAY_TICKS;
    }

    let path = target.ok_or_else(|| format!("missing target path\n\n{}", usage()))?;
    let command = match subcmd.as_str() {
        "inspect-game" => {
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
            Command::InspectGame { path, encoding }
        }
        "inspect-corpus" => {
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
            Command::InspectCorpus {
                dir: path,
                encoding,
            }
        }
        "audit-game" => {
            if enter_gameplay {
                return Err(
                    "--enter-gameplay is only supported for boot/stress subcommands".to_owned(),
                );
            }
            Command::AuditGame {
                path,
                encoding,
                check_invariants,
            }
        }
        "audit-corpus" => {
            if enter_gameplay {
                return Err(
                    "--enter-gameplay is only supported for boot/stress subcommands".to_owned(),
                );
            }
            Command::AuditCorpus {
                dir: path,
                encoding,
                check_invariants,
            }
        }
        "stress-game" => Command::StressGame {
            path,
            ticks,
            mode,
            input_script,
            fallback_font,
            save_dir,
            strict_flicker: check_invariants,
            enter_gameplay,
        },
        "stress-corpus" => {
            if save_dir.is_some() {
                return Err("--save-dir is only supported for boot-game and stress-game".to_owned());
            }
            Command::StressCorpus {
                dir: path,
                ticks,
                mode,
                input_script,
                fallback_font,
                strict_flicker: check_invariants,
                enter_gameplay,
            }
        }
        "boot-game" if stress_invariants => Command::StressGame {
            path,
            ticks,
            mode,
            input_script,
            fallback_font,
            save_dir,
            strict_flicker: check_invariants,
            enter_gameplay,
        },
        "boot-corpus" if stress_invariants => {
            if save_dir.is_some() {
                return Err("--save-dir is only supported for boot-game and stress-game".to_owned());
            }
            Command::StressCorpus {
                dir: path,
                ticks,
                mode,
                input_script,
                fallback_font,
                strict_flicker: check_invariants,
                enter_gameplay,
            }
        }
        "boot-game" => Command::BootGame {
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
        },
        "boot-corpus" => {
            if save_dir.is_some() {
                return Err("--save-dir is only supported for boot-game".to_owned());
            }
            Command::BootCorpus {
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
            }
        }
        other => return Err(format!("unknown subcommand: {other}\n\n{}", usage())),
    };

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
     wolf-cli inspect-game <dir-or-zip> [--json] [--encoding auto|utf8|cp932|gbk|big5] [--dxa-key <str>]\n  \
     wolf-cli inspect-corpus <dir-of-zips> [--json] [--encoding auto|utf8|cp932|gbk|big5] [--dxa-key <str>]\n  \
     wolf-cli audit-game <dir-or-zip> [--check-invariants] [--json] [--encoding auto|utf8|cp932|gbk|big5] [--dxa-key <str>]\n  \
     wolf-cli audit-corpus <dir-of-zips> [--check-invariants] [--json] [--encoding auto|utf8|cp932|gbk|big5] [--dxa-key <str>]\n  \
     wolf-cli stress-game <dir-or-zip> [--ticks 300] [--mode strict|compat] [--enter-gameplay] [--input-script <tick:action:hold,...>] [--font <path.ttf>] [--save-dir <dir>] [--dxa-key <str>] [--check-invariants] [--json]\n  \
     wolf-cli stress-corpus <dir-of-zips> [--ticks 300] [--mode strict|compat] [--enter-gameplay] [--input-script <tick:action:hold,...>] [--font <path.ttf>] [--dxa-key <str>] [--check-invariants] [--json]\n  \
     wolf-cli boot-game <dir-or-zip> [--ticks 300] [--mode strict|compat] [--enter-gameplay] [--input-script <tick:action:hold,...>] [--dump-ticks <t1,t2,...>] [--dump-frame <path.png>] [--dump-dir <dir>] [--font <path.ttf>] [--save-dir <dir>] [--dxa-key <str>] [--trace-waits] [--stuck-ticks <N>] [--stuck-dump <path.json>] [--check-invariants] [--stress-invariants] [--json]\n  \
     wolf-cli boot-corpus <dir-of-zips> [--ticks 300] [--mode strict|compat] [--enter-gameplay] [--input-script <tick:action:hold,...>] [--dump-ticks <t1,t2,...>] [--dump-dir <dir>] [--font <path.ttf>] [--dxa-key <str>] [--trace-waits] [--stuck-ticks <N>] [--check-invariants] [--stress-invariants] [--json]\n\n\
     Modes:\n  \
     --mode compat (default): native-tolerant execution; degrades dangling DB/CE references and aggregates repeated diagnostics.\n  \
     --mode strict: zero-tolerance spec/CI mode; faults immediately on dangling references or unsupported paths."
        .to_owned()
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args()) {
        Ok(a) => a,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };

    match args.command {
        Command::InspectGame { path, encoding } => {
            let options = ParseOptions::with_encoding(encoding);
            match inspect_game_with_dxa_keys(&path, &options, &args.dxa_keys) {
                Ok(report) => {
                    if args.json {
                        if !print_json(&report) {
                            return ExitCode::FAILURE;
                        }
                    } else {
                        print!("{}", format_game_report_human(&report));
                    }
                    if report.is_ok() {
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
        Command::InspectCorpus { dir, encoding } => {
            let options = ParseOptions::with_encoding(encoding);
            match inspect_corpus_with_dxa_keys(&dir, &options, &args.dxa_keys) {
                Ok(report) => {
                    if args.json {
                        if !print_json(&report) {
                            return ExitCode::FAILURE;
                        }
                    } else {
                        print!("{}", format_corpus_report_human(&report));
                    }
                    if report.is_ok() {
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
        Command::AuditGame {
            path,
            encoding,
            check_invariants,
        } => {
            let options = ParseOptions::with_encoding(encoding);
            match audit_game_with_dxa_keys(&path, &options, &args.dxa_keys) {
                Ok(report) => {
                    if args.json {
                        if !print_json(&report) {
                            return ExitCode::FAILURE;
                        }
                    } else {
                        print!("{}", format_audit_report_human(&report));
                    }
                    let ok = if check_invariants {
                        report.passed_invariants()
                    } else {
                        report.failures.is_empty()
                    };
                    if ok {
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
        Command::AuditCorpus {
            dir,
            encoding,
            check_invariants,
        } => {
            let options = ParseOptions::with_encoding(encoding);
            match audit_corpus_with_dxa_keys(&dir, &options, &args.dxa_keys) {
                Ok(report) => {
                    if args.json {
                        if !print_json(&report) {
                            return ExitCode::FAILURE;
                        }
                    } else {
                        print!("{}", format_audit_report_human(&report));
                    }
                    let ok = if check_invariants {
                        report.passed_invariants()
                    } else {
                        report.failures.is_empty()
                    };
                    if ok {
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
                dxa_keys: args.dxa_keys,
                ..StressOptions::default()
            };
            match stress_game(&path, &opts) {
                Ok(report) => {
                    if args.json {
                        if !print_json(&report) {
                            return ExitCode::FAILURE;
                        }
                    } else {
                        print!("{}", format_stress_game_report_human(&report));
                    }
                    let ok = report.passed() && (!strict_flicker || report.stress.passed_strict());
                    if ok {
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
                dxa_keys: args.dxa_keys,
                ..StressOptions::default()
            };
            match stress_corpus(&dir, &opts) {
                Ok(report) => {
                    if args.json {
                        if !print_json(&report) {
                            return ExitCode::FAILURE;
                        }
                    } else {
                        print!("{}", format_stress_corpus_report_human(&report));
                    }
                    let hard_ok =
                        !report.games.is_empty() && report.hard_ok_count == report.games.len();
                    let strict_ok = !strict_flicker || report.strict_ok_count == report.games.len();
                    if hard_ok && strict_ok {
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
                dxa_keys: args.dxa_keys,
            };
            match boot_game(&path, &opts) {
                Ok(report) => {
                    if args.json {
                        if !print_json(&report) {
                            return ExitCode::FAILURE;
                        }
                    } else {
                        print!("{}", format_boot_report_human(&report));
                    }
                    if report.passed_gate(check_invariants) {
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
                dxa_keys: args.dxa_keys,
            };
            match boot_corpus_with_options(&dir, &opts) {
                Ok(report) => {
                    if args.json {
                        if !print_json(&report) {
                            return ExitCode::FAILURE;
                        }
                    } else {
                        print!("{}", format_boot_corpus_report_human(&report));
                    }
                    let ticks_ok = report.full_ticks_ok_count == report.games.len()
                        && !report.games.is_empty();
                    let inv_ok =
                        !check_invariants || report.invariants_ok_count == report.games.len();
                    if ticks_ok && inv_ok {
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
    }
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
mod tests {
    use super::*;

    #[test]
    fn parse_args_supports_check_invariants_on_boot_subcommands() {
        let game = parse_args(
            ["wolf-cli", "boot-game", "game.zip", "--check-invariants"]
                .into_iter()
                .map(str::to_owned),
        )
        .expect("parse boot-game");
        assert!(matches!(
            game.command,
            Command::BootGame {
                check_invariants: true,
                ..
            }
        ));

        let audit = parse_args(
            ["wolf-cli", "audit-corpus", "/tmp/corpus", "--json"]
                .into_iter()
                .map(str::to_owned),
        )
        .expect("parse audit-corpus");
        assert!(audit.json);
        assert!(matches!(audit.command, Command::AuditCorpus { .. }));

        let stress = parse_args(
            ["wolf-cli", "stress-corpus", "/tmp/corpus", "--ticks", "60"]
                .into_iter()
                .map(str::to_owned),
        )
        .expect("parse stress-corpus");
        assert!(matches!(
            stress.command,
            Command::StressCorpus { ticks: 60, .. }
        ));

        let boot_stress = parse_args(
            ["wolf-cli", "boot-game", "game.zip", "--stress-invariants"]
                .into_iter()
                .map(str::to_owned),
        )
        .expect("parse boot-game --stress-invariants");
        assert!(matches!(boot_stress.command, Command::StressGame { .. }));

        let corpus = parse_args(
            [
                "wolf-cli",
                "boot-corpus",
                "/tmp/corpus",
                "--ticks",
                "120",
                "--check-invariants",
            ]
            .into_iter()
            .map(str::to_owned),
        )
        .expect("parse boot-corpus");
        assert!(matches!(
            corpus.command,
            Command::BootCorpus {
                ticks: 120,
                check_invariants: true,
                ..
            }
        ));

        assert!(
            parse_args(
                ["wolf-cli", "inspect-game", "game.zip", "--check-invariants"]
                    .into_iter()
                    .map(str::to_owned)
            )
            .is_err()
        );
        assert!(
            parse_args(
                [
                    "wolf-cli",
                    "inspect-corpus",
                    "/tmp/corpus",
                    "--check-invariants"
                ]
                .into_iter()
                .map(str::to_owned)
            )
            .is_err()
        );

        // --enter-gameplay defaults ticks to 1800, respects explicit --ticks, and works on boot/stress.
        let gp_default = parse_args(
            [
                "wolf-cli",
                "boot-corpus",
                "/tmp/corpus",
                "--enter-gameplay",
                "--check-invariants",
            ]
            .into_iter()
            .map(str::to_owned),
        )
        .expect("parse boot-corpus --enter-gameplay");
        assert!(matches!(
            gp_default.command,
            Command::BootCorpus {
                ticks: DEFAULT_ENTER_GAMEPLAY_TICKS,
                enter_gameplay: true,
                check_invariants: true,
                ..
            }
        ));

        let gp_custom = parse_args(
            [
                "wolf-cli",
                "stress-game",
                "game.zip",
                "--enter-gameplay",
                "--ticks",
                "600",
            ]
            .into_iter()
            .map(str::to_owned),
        )
        .expect("parse stress-game --enter-gameplay --ticks 600");
        assert!(matches!(
            gp_custom.command,
            Command::StressGame {
                ticks: 600,
                enter_gameplay: true,
                ..
            }
        ));

        assert!(
            parse_args(
                ["wolf-cli", "audit-game", "game.zip", "--enter-gameplay"]
                    .into_iter()
                    .map(str::to_owned)
            )
            .is_err()
        );

        let keyed = parse_args(
            [
                "wolf-cli",
                "inspect-game",
                "game.zip",
                "--dxa-key",
                "custom-key-1",
                "--dxa-key",
                "custom-key-2",
            ]
            .into_iter()
            .map(str::to_owned),
        )
        .expect("parse inspect-game --dxa-key");
        assert_eq!(keyed.dxa_keys, vec!["custom-key-1", "custom-key-2"]);
    }
}
