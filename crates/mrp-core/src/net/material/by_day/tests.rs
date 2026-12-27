use super::*;

#[test]
fn hand_tables() -> Result<(), PlanError> {
    // Friday 9 through Thursday 15. Daily needs, receipts, opening,
    // floor, minimum, expiring on 11, window, anchor, (day, lot).
    use CombineStart::{FirstNeed as F, Fixed as B};
    let zero = [0; 7];
    let cases = [
        (
            [0, 3, 0, 1, 0, 0, 0],
            zero,
            1,
            0,
            1,
            0,
            0,
            F,
            vec![(10, 2), (12, 1)],
        ),
        (
            [0, 0, 4, 0, 0, 0, 0],
            [3, 0, 0, 0, 0, 0, 0],
            0,
            0,
            1,
            0,
            0,
            F,
            vec![(11, 1)],
        ),
        (
            [0, 0, 4, 0, 0, 0, 0],
            [0, 0, 0, 0, 3, 0, 0],
            0,
            0,
            1,
            0,
            0,
            F,
            vec![(11, 1)],
        ),
        (
            [0, 0, 2 + 3, 0, 0, 0, 0],
            zero,
            0,
            0,
            1,
            0,
            0,
            F,
            vec![(11, 5)],
        ),
        (
            [0, 0, 0, 6, 18, 0, 0],
            [0, 0, 0, 0, 18, 0, 0],
            0,
            0,
            1,
            0,
            7,
            F,
            vec![(12, 6)],
        ),
        (
            [0, 0, 3, 0, 0, 0, 0],
            zero,
            2,
            5,
            1,
            0,
            0,
            F,
            vec![(9, 3), (11, 3)],
        ),
        ([1, 0, 2, 0, 0, 0, 0], zero, 0, 0, 5, 0, 0, F, vec![(9, 5)]),
        ([1, 0, 0, 2, 0, 0, 0], zero, 0, 0, 1, 4, 0, F, vec![(12, 2)]),
        (
            [0, 2, 0, 0, 3, 0, 0],
            [0, 0, 1, 0, 0, 0, 0],
            0,
            0,
            1,
            0,
            7,
            F,
            vec![(10, 4)],
        ),
        (
            [0, 2, 0, 0, 3, 0, 0],
            [0, 0, 1, 0, 0, 0, 0],
            0,
            0,
            1,
            0,
            7,
            B,
            vec![(10, 2), (13, 2)],
        ),
    ];
    // January 9 is Friday. The next fixed week starts on January 12.
    let date = |n| NaiveDate::from_ymd_opt(2026, 1, n).unwrap_or_default();
    for (needs, supply, stock, safety, min, expiry, days, anchor, expected) in cases {
        let mut input = Input::new(date(9), days, anchor);
        input.stock = stock.into();
        input.safety = safety.into();
        input.expiry.insert(date(11), expiry.into());
        for (day, (n, s)) in (9..).zip(needs.into_iter().zip(supply)) {
            input.days.insert(
                date(day),
                Day {
                    need: n.into(),
                    supply: s.into(),
                    ..Day::default()
                },
            );
        }
        let result = input.run(
            |_, _, _| None,
            |_, _| true,
            |peaks, _, _| Ok(vec![peaks.last().unwrap().units.max(min.into())]),
        )?;
        let actual: Vec<_> = result.iter().map(|l| (l.due, l.units)).collect();
        assert_eq!(
            actual,
            expected
                .into_iter()
                .map(|(d, q)| (date(d), q.into()))
                .collect::<Vec<_>>()
        );
    }
    Ok(())
}

#[test]
fn arrival_uses_the_gap_before_late_receipts() -> Result<(), PlanError> {
    use crate::fixture::day;
    let mut input = Input::new(day(0), 0, CombineStart::FirstNeed);
    input.tolerance = 2;
    for d in [0, 20] {
        input.days.entry(day(d)).or_default().need = Decimal::TEN;
    }
    for (d, q) in [(2, 6), (8, 4)] {
        let row = input.days.entry(day(d)).or_default();
        row.supply = q.into();
        row.open = row.supply;
    }
    let lots = input.run(
        |_, q, _| i32::try_from(q).ok().map(day),
        |_, _| true,
        |peaks, _, _| Ok(vec![peaks.last().unwrap().units]),
    )?;
    assert_eq!(
        lots.iter().map(|l| (l.due, l.units)).collect::<Vec<_>>(),
        [(day(20), Decimal::TEN)]
    );
    Ok(())
}
