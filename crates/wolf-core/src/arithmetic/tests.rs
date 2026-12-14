use super::*;

#[test]
fn park_miller_rng_matches_ida_verified_vectors() {
    for (seed, a, b, expected, next_state) in [
        (1, 1, 3, 2, 16_807),
        (1, 600, 400, 524, 16_807),
        (1, -200, -500, -248, 16_807),
        (1, 0, 0, 0, 16_807),
        (120_000, -30, 30, 0, 1_147_995_752),
        (u32::MAX, -100, 100, 24, 16_807),
        (1, i32::MIN, i32::MAX, -2_147_483_647, 16_807),
        (1, 0, i32::MIN, -2_147_466_841, 16_807),
    ] {
        let mut rng = WolfRng::new(seed);
        let value = rng.random_inclusive(a, b).unwrap();
        assert_eq!(value, expected, "seed={seed} range={a}..={b}");
        assert_eq!(rng.state(), next_state, "seed={seed}");
    }

    // Sequence vector from wolf-rs native_rng.rs (12 draws of 0..=999_999 from seed 1)
    let mut rng = WolfRng::new(1);
    let mut draws = Vec::new();
    for _ in 0..12 {
        draws.push(rng.random_inclusive(0, 999_999).unwrap());
    }
    assert_eq!(rng.state(), 1_784_484_492);
    assert_eq!(draws[9], 564_440);
}

#[test]
fn rng_zero_reseed_boundaries_fail_without_mutating_state() {
    for seed in [0, 2_147_483_647, 4_294_967_294] {
        let mut rng = WolfRng::new(seed);
        assert_eq!(
            rng.random_inclusive(1, 3),
            Err(ArithmeticError::RngZeroReseedRequired)
        );
        assert_eq!(rng.state(), seed);
    }
}

#[test]
fn wolf_integer_clamping_div_zero_and_math_functions() {
    let mut rng = WolfRng::new(1);
    // ±2,000,000,000 clamp on add/sub/mul
    assert_eq!(
        WolfInteger::compute_binary(1_500_000_000, 1_500_000_000, BinaryOp::Add, &mut rng).unwrap(),
        WOLF_INT_MAX
    );
    assert_eq!(
        WolfInteger::compute_binary(-1_500_000_000, 1_500_000_000, BinaryOp::Sub, &mut rng)
            .unwrap(),
        WOLF_INT_MIN
    );
    assert_eq!(
        WolfInteger::compute_binary(100_000, 100_000, BinaryOp::Mul, &mut rng).unwrap(),
        WOLF_INT_MAX
    );
    assert_eq!(
        WolfInteger::compute_binary(-100_000, 100_000, BinaryOp::Mul, &mut rng).unwrap(),
        WOLF_INT_MIN
    );

    // Division / remainder by zero substitutes 1
    assert_eq!(
        WolfInteger::compute_binary(42, 0, BinaryOp::Div, &mut rng).unwrap(),
        42
    );
    assert_eq!(
        WolfInteger::compute_binary(42, 0, BinaryOp::Rem, &mut rng).unwrap(),
        0
    );
    assert_eq!(
        WolfInteger::compute_binary(i32::MIN, -1, BinaryOp::Div, &mut rng),
        Err(ArithmeticError::DivisionOverflow)
    );
    assert_eq!(
        WolfInteger::compute_binary(i32::MIN, -1, BinaryOp::Rem, &mut rng),
        Err(ArithmeticError::RemainderOverflow)
    );

    // ±999,999 clamp on update
    assert_eq!(
        WolfInteger::apply_update(999_998, 5, UpdateOp::Add, true).unwrap(),
        999_999
    );
    assert_eq!(
        WolfInteger::apply_update(-999_998, 5, UpdateOp::Sub, true).unwrap(),
        -999_999
    );

    // Signed shift
    assert_eq!(WolfInteger::signed_shift(1, 4), 16);
    assert_eq!(WolfInteger::signed_shift(-16, -2), -4);

    // Trig & sqrt (GamePro constants)
    assert_eq!(WolfInteger::sine(0), 0);
    assert_eq!(WolfInteger::sine(900), 1000);
    assert_eq!(WolfInteger::cosine(0), 1000);
    assert_eq!(WolfInteger::cosine(1800), -1000);
    assert_eq!(WolfInteger::sqrt(4), 2000);
    assert_eq!(WolfInteger::sqrt(-9), 0);

    // Angle (tenths of a degree)
    assert_eq!(WolfInteger::angle(1, 0), 0);
    assert_eq!(WolfInteger::angle(0, 1), 900);
    assert_eq!(WolfInteger::angle(-1, 0), 1800);
    assert_eq!(WolfInteger::angle(0, -1), 2700);
}

#[test]
fn variable_address_decoding_covers_all_wolf_banks() {
    assert_eq!(
        decode_address(2_000_042, None).unwrap(),
        VarAddress::Global(42)
    );
    assert_eq!(
        decode_address(1_100_007, None).unwrap(),
        VarAddress::Event(7)
    );
    assert_eq!(
        decode_address(1_000_123, None).unwrap(),
        VarAddress::MapEvent { event: 12, slot: 3 }
    );
    assert_eq!(
        decode_address(9_000_033, None).unwrap(),
        VarAddress::System(33)
    );
    assert_eq!(
        decode_address(15_002_315, None).unwrap(),
        VarAddress::Common {
            common_id: 23,
            slot: 15
        }
    );
    assert_eq!(
        decode_address(1_600_015, Some(23)).unwrap(),
        VarAddress::Common {
            common_id: 23,
            slot: 15
        }
    );
    assert_eq!(
        decode_address(1_600_015, None),
        Err(ArithmeticError::MissingCommonContext(1_600_015))
    );

    // String banks
    assert_eq!(
        decode_address(3_000_005, None).unwrap(),
        VarAddress::String(StringVarAddress::Global(5))
    );
    assert_eq!(
        decode_address(9_900_080, None).unwrap(),
        VarAddress::String(StringVarAddress::System(80))
    );
    assert_eq!(
        decode_address(15_001_705, None).unwrap(),
        VarAddress::String(StringVarAddress::Common {
            common_id: 17,
            slot: 5
        })
    );
    assert_eq!(
        decode_address(1_600_005, Some(17)).unwrap(),
        VarAddress::String(StringVarAddress::Common {
            common_id: 17,
            slot: 5
        })
    );
    assert!(decode_numeric_address(3_000_005, None).is_err());

    // Database banks
    let db_mutable = DatabaseAddress::decode(1_109_000_700).unwrap();
    assert_eq!(
        db_mutable,
        DatabaseAddress {
            kind: DatabaseKind::Mutable,
            type_id: 9,
            row: 7,
            field: 0,
        }
    );
    assert_eq!(db_mutable.encode(), Some(1_109_000_700));
    assert_eq!(
        decode_address(1_311_000_200, None).unwrap(),
        VarAddress::Database(DatabaseAddress {
            kind: DatabaseKind::System,
            type_id: 11,
            row: 2,
            field: 0,
        })
    );
    assert_eq!(
        DatabaseAddress::decode(1_007_123_456).unwrap().kind,
        DatabaseKind::User
    );
    assert!(DatabaseAddress::decode(1_200_000_000).is_none());

    // Literals vs variables
    assert_eq!(decode_operand(-500, None).unwrap(), Operand::Literal(-500));
    assert_eq!(
        decode_operand(999_999, None).unwrap(),
        Operand::Literal(999_999)
    );
    assert_eq!(
        decode_operand(2_000_000, None).unwrap(),
        Operand::Var(VarAddress::Global(0))
    );
}

#[test]
fn parse_native_integer_matches_atoi_with_overflow_checks() {
    assert_eq!(WolfInteger::parse_native_integer("  -42abc").unwrap(), -42);
    assert_eq!(WolfInteger::parse_native_integer("+123").unwrap(), 123);
    assert_eq!(WolfInteger::parse_native_integer("no digits").unwrap(), 0);
    assert_eq!(
        WolfInteger::parse_native_integer("99999999999999"),
        Err(ArithmeticError::AtoiOverflow)
    );
}

#[test]
fn unmapped_numeric_address_matches_wolf372_gaps_without_aliasing_16m() {
    // Valid mapped banks are never classified as unmapped.
    assert!(!is_unmapped_numeric_address(999_999));
    assert!(!is_unmapped_numeric_address(2_000_000));
    assert!(!is_unmapped_numeric_address(3_999_999));
    assert!(!is_unmapped_numeric_address(8_000_000));
    assert!(!is_unmapped_numeric_address(9_199_999));
    assert!(!is_unmapped_numeric_address(9_900_000));
    assert!(!is_unmapped_numeric_address(9_999_999));
    assert!(!is_unmapped_numeric_address(15_000_000));
    assert!(!is_unmapped_numeric_address(15_999_999));
    assert!(!is_unmapped_numeric_address(1_000_000_000));

    // Unmapped gaps matching native `Game.exe` `sub_9CB460` / `sub_9C8A90`:
    assert!(is_unmapped_numeric_address(4_000_000));
    assert!(is_unmapped_numeric_address(7_999_999));
    assert!(is_unmapped_numeric_address(9_200_000));
    assert!(is_unmapped_numeric_address(9_899_999));
    assert!(is_unmapped_numeric_address(10_000_000));
    assert!(is_unmapped_numeric_address(14_999_999));
    assert!(is_unmapped_numeric_address(16_000_000));
    assert!(is_unmapped_numeric_address(16_045_110));
    assert!(is_unmapped_numeric_address(999_999_999));

    // Strict decode still fails with InvalidAddress (never aliases 16_xxx_xxx -> 15_xxx_xxx).
    assert_eq!(
        decode_address(16_045_110, None),
        Err(ArithmeticError::InvalidAddress(16_045_110))
    );
}
