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
