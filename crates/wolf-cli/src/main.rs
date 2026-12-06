#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;

use wolf_cli::{
    format_corpus_report_human, format_game_report_human, inspect_corpus, inspect_game,
};
use wolf_data::{ParseOptions, TextEncoding};

enum Command {
    InspectGame(PathBuf),
    InspectCorpus(PathBuf),
}

struct CliArgs {
    command: Command,
    json: bool,
    encoding: TextEncoding,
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

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--json" => json = true,
            "--encoding" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "missing value for --encoding".to_owned())?;
                encoding = parse_encoding(&val)?;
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

    let path = target.ok_or_else(|| format!("missing target path\n\n{}", usage()))?;
    let command = match subcmd.as_str() {
        "inspect-game" => Command::InspectGame(path),
        "inspect-corpus" => Command::InspectCorpus(path),
        other => return Err(format!("unknown subcommand: {other}\n\n{}", usage())),
    };

    Ok(CliArgs {
        command,
        json,
        encoding,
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

fn usage() -> String {
    "Usage:\n  \
     wolf-cli inspect-game <dir-or-zip> [--json] [--encoding auto|utf8|cp932|gbk|big5]\n  \
     wolf-cli inspect-corpus <dir-of-zips> [--json] [--encoding auto|utf8|cp932|gbk|big5]"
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

    let options = ParseOptions::with_encoding(args.encoding);

    match args.command {
        Command::InspectGame(path) => match inspect_game(&path, &options) {
            Ok(report) => {
                if args.json {
                    match serde_json::to_string_pretty(&report) {
                        Ok(s) => println!("{s}"),
                        Err(e) => {
                            eprintln!("JSON serialization error: {e}");
                            return ExitCode::FAILURE;
                        }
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
        },
        Command::InspectCorpus(dir) => match inspect_corpus(&dir, &options) {
            Ok(report) => {
                if args.json {
                    match serde_json::to_string_pretty(&report) {
                        Ok(s) => println!("{s}"),
                        Err(e) => {
                            eprintln!("JSON serialization error: {e}");
                            return ExitCode::FAILURE;
                        }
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
        },
    }
}
