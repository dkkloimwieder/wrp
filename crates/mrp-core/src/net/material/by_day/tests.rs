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
            vec![(11, 4)],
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
            input.uses.insert(date(day), n.into());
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
            &mut (),
            |_, _, _| Ok((|_| true, None::<()>)),
            |_, peaks, _, _| Ok(vec![peaks.last().unwrap().units.max(min.into())]),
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
