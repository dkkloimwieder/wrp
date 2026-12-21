use sqlx::PgPool;
use wamn_mrp::test_util::flow;

#[sqlx::test(migrations = "../../migrations")]
async fn plan_firm_convert_and_replan_three_families(pool: PgPool) -> Result<(), wamn_mrp::Error> {
    let report = flow::run(&pool, 3).await?;

    for letter in 'a'..='f' {
        // Epic wrp-9dz findings c and d cover excess soft safety stock and shifted availability.
        let expected = match letter {
            'c' => (
                3,
                vec![("purchase_order_line depot M safety_stock_refill", 3, None)],
            ),
            'd' => (
                2,
                vec![
                    ("forecast later", 1, Some("FG1")),
                    ("sales_line earlier", 1, Some("FG3")),
                ],
            ),
            _ => (0, vec![]),
        };
        let actual = report.checks.get(&letter).map(|check| {
            let cases = check
                .cases
                .iter()
                .map(|(label, case)| {
                    // Only d has one specific item per case.
                    let item = if letter == 'd' {
                        case.item.as_deref()
                    } else {
                        None
                    };
                    (label.as_str(), case.count, item)
                })
                .collect::<Vec<_>>();
            (check.failures(), cases)
        });
        assert_eq!(
            actual,
            Some(expected),
            "check {letter} changed\n{}",
            report.details
        );
    }
    Ok(())
}
