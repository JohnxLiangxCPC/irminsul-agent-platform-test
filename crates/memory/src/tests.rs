use super::*;

fn budget() -> Budget {
    Budget {
        model_tokens: 21,
        instructions: 2,
        schemas: 3,
        input: 2,
        output: 3,
        pending_pairs: 3,
        count: |pair| pair.user.len() + pair.answer.len(),
    }
}
fn turn(id: u128, len: usize) -> Turn {
    Turn {
        run: Uuid::from_u128(id),
        sources: vec![],
        text: Pair {
            user: "u".repeat(len),
            answer: "a".repeat(len),
        },
    }
}

#[test]
fn preserve_order_of_newest_complete_pairs_with_tighter_ceiling() {
    let newest = || [turn(3, 1), turn(2, 3), turn(1, 1)];
    let ids = |budget: Budget, limits| {
        budget
            .select(limits, newest())
            .unwrap()
            .into_iter()
            .map(|t| t.run.as_u128())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(budget(), Limits::default()), [2, 3]);
    assert_eq!(
        ids(
            budget(),
            Limits {
                turns: 1,
                context_tokens: 2048
            }
        ),
        [3]
    );
    assert_eq!(
        ids(
            budget(),
            Limits {
                turns: 6,
                context_tokens: 20
            }
        ),
        [3]
    );
    assert!(
        ids(
            Budget {
                model_tokens: 13,
                ..budget()
            },
            Limits::default()
        )
        .is_empty()
    );
    assert_eq!(
        ids(
            Budget {
                pending_pairs: 4,
                ..budget()
            },
            Limits::default()
        ),
        [3]
    );
}

#[test]
fn reject_unaffordable_current_request_and_invalid_meter() {
    for bad in [
        Budget {
            output: usize::MAX,
            ..budget()
        },
        Budget {
            model_tokens: 12,
            ..budget()
        },
        Budget {
            count: |_| 0,
            ..budget()
        },
    ] {
        assert!(matches!(
            bad.select(Limits::default(), [turn(1, 1)]),
            Err(Failure::TooLarge)
        ));
    }
}

#[test]
fn clamp_project_settings_and_keep_transitive_sources() {
    let limits = Limits {
        turns: usize::MAX,
        context_tokens: usize::MAX,
    };
    let meter = Budget {
        model_tokens: usize::MAX,
        ..budget()
    };
    let history = meter
        .select(limits, (1..=10).rev().map(|i| turn(i, 2)))
        .unwrap();
    assert_eq!(history.len(), 6);
    assert!(meter.select(limits, [turn(1, 1024)]).unwrap().is_empty());
    let mut inherited = turn(3, 2);
    inherited.sources = vec![Uuid::from_u128(1), Uuid::from_u128(2)];
    let refs = sources(&[Uuid::from_u128(2)], &[inherited]).unwrap();
    assert_eq!(
        refs.iter().map(|id| id.as_u128()).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    let refs: Vec<_> = (1..=MAX_SOURCES as u128).map(Uuid::from_u128).collect();
    assert_eq!(sources(&refs, &[turn(999, 2)]), Err(Failure::TooLarge));
}
