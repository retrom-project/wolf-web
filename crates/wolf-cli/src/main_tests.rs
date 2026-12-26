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
        Command::BootGame { ref options, .. } if options.check_invariants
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
        Command::StressCorpus { ref options, .. } if options.ticks == 60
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
        Command::BootCorpus { ref options, .. }
            if options.ticks == 120 && options.check_invariants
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
        Command::BootCorpus { ref options, .. }
            if options.ticks == DEFAULT_ENTER_GAMEPLAY_TICKS
                && options.enter_gameplay
                && options.check_invariants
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
        Command::StressGame { ref options, .. }
            if options.ticks == 600 && options.enter_gameplay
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

#[test]
fn parse_args_supports_build_synth_game() {
    let synth = parse_args(
        [
            "wolf-cli",
            "build-synth-game",
            "--output",
            "/tmp/out.zip",
            "--bgm-seconds",
            "6",
            "--json",
        ]
        .into_iter()
        .map(str::to_owned),
    )
    .expect("parse build-synth-game");
    assert!(synth.json);
    assert!(matches!(
        synth.command,
        Command::BuildSynthGame { bgm_seconds: 6, .. }
    ));

    let positional = parse_args(
        ["wolf-cli", "build-synth-game", "/tmp/pos.zip"]
            .into_iter()
            .map(str::to_owned),
    )
    .expect("parse positional build-synth-game");
    assert!(matches!(
        positional.command,
        Command::BuildSynthGame { bgm_seconds: 4, .. }
    ));

    assert!(
        parse_args(
            [
                "wolf-cli",
                "build-synth-game",
                "--output",
                "/tmp/out.zip",
                "--bgm-seconds",
                "0"
            ]
            .into_iter()
            .map(str::to_owned),
        )
        .is_err()
    );
    assert!(
        parse_args(
            [
                "wolf-cli",
                "inspect-game",
                "game.zip",
                "--output",
                "/tmp/x.zip"
            ]
            .into_iter()
            .map(str::to_owned),
        )
        .is_err()
    );
    assert!(
        parse_args(
            ["wolf-cli", "inspect-game", "game.zip", "--bgm-seconds", "2"]
                .into_iter()
                .map(str::to_owned),
        )
        .is_err()
    );
}

#[test]
fn parse_args_wires_encoding_into_boot_and_stress_subcommands() {
    let boot_game = parse_args(
        ["wolf-cli", "boot-game", "game.zip", "--encoding", "gbk"]
            .into_iter()
            .map(str::to_owned),
    )
    .expect("parse boot-game --encoding gbk");
    assert!(matches!(
        boot_game.command,
        Command::BootGame { ref options, .. } if options.encoding == TextEncoding::Gbk
    ));

    let boot_corpus = parse_args(
        [
            "wolf-cli",
            "boot-corpus",
            "/tmp/corpus",
            "--encoding",
            "big5",
        ]
        .into_iter()
        .map(str::to_owned),
    )
    .expect("parse boot-corpus --encoding big5");
    assert!(matches!(
        boot_corpus.command,
        Command::BootCorpus { ref options, .. } if options.encoding == TextEncoding::Big5
    ));

    let stress_game = parse_args(
        ["wolf-cli", "stress-game", "game.zip", "--encoding", "cp932"]
            .into_iter()
            .map(str::to_owned),
    )
    .expect("parse stress-game --encoding cp932");
    assert!(matches!(
        stress_game.command,
        Command::StressGame { ref options, .. } if options.encoding == TextEncoding::Cp932
    ));

    let stress_corpus = parse_args(
        [
            "wolf-cli",
            "stress-corpus",
            "/tmp/corpus",
            "--encoding",
            "cp1252",
        ]
        .into_iter()
        .map(str::to_owned),
    )
    .expect("parse stress-corpus --encoding cp1252");
    assert!(matches!(
        stress_corpus.command,
        Command::StressCorpus { ref options, .. } if options.encoding == TextEncoding::Cp1252
    ));
}

#[test]
fn parse_args_supports_recursive_on_all_corpus_subcommands_and_rejects_single_game() {
    let inspect = parse_args(
        ["wolf-cli", "inspect-corpus", "/tmp/corpus", "--recursive"]
            .into_iter()
            .map(str::to_owned),
    )
    .expect("parse inspect-corpus --recursive");
    assert!(matches!(
        inspect.command,
        Command::InspectCorpus {
            recursive: true,
            ..
        }
    ));

    let audit = parse_args(
        ["wolf-cli", "audit-corpus", "/tmp/corpus", "--recursive"]
            .into_iter()
            .map(str::to_owned),
    )
    .expect("parse audit-corpus --recursive");
    assert!(matches!(
        audit.command,
        Command::AuditCorpus {
            recursive: true,
            ..
        }
    ));

    let boot = parse_args(
        ["wolf-cli", "boot-corpus", "/tmp/corpus", "--recursive"]
            .into_iter()
            .map(str::to_owned),
    )
    .expect("parse boot-corpus --recursive");
    assert!(matches!(
        boot.command,
        Command::BootCorpus { ref options, .. } if options.recursive
    ));

    let stress = parse_args(
        ["wolf-cli", "stress-corpus", "/tmp/corpus", "--recursive"]
            .into_iter()
            .map(str::to_owned),
    )
    .expect("parse stress-corpus --recursive");
    assert!(matches!(
        stress.command,
        Command::StressCorpus { ref options, .. } if options.recursive
    ));

    for single_cmd in ["inspect-game", "audit-game", "boot-game", "stress-game"] {
        assert!(
            parse_args(
                ["wolf-cli", single_cmd, "game.zip", "--recursive"]
                    .into_iter()
                    .map(str::to_owned),
            )
            .is_err(),
            "--recursive must be rejected on {single_cmd}"
        );
    }
}
