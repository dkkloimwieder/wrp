//! The proposed changes of items with a problem.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

use rust_decimal::Decimal;
use sim_core::problems::holding_cost;
use sim_core::proposals::{
    ItemFacts, NoProposal, SupplyType, lot_size, supply_risk, too_little_stock, too_much_stock,
    unstable_plan,
};
use sim_core::settings::{Change, ItemEntry};

fn dec(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn item() -> ItemFacts {
    ItemFacts {
        item: "P".into(),
        site: "S".into(),
        whole_units: true,
        daily_demand: Some(dec("1.2")),
        order_period_days: Some(7),
        ..ItemFacts::default()
    }
}

/// An item with one setup of 160 for each order of 30 days.
fn made() -> ItemFacts {
    ItemFacts {
        supply: SupplyType::Made,
        average_order_qty: dec("300"),
        days_of_order: dec("30"),
        setup_cost: dec("160"),
        // Half an order for 30 days costs 1,232.88 at 20 percent.
        unit_cost: dec("500"),
        order_period_days: Some(30),
        ..item()
    }
}

fn stock(units: &str) -> Result<ItemEntry, NoProposal> {
    Ok(ItemEntry {
        item: "P".into(),
        site: "S".into(),
        safety_stock_qty: Some(Change::Set(dec(units))),
        ..ItemEntry::default()
    })
}

fn period(days: u32) -> Result<ItemEntry, NoProposal> {
    Ok(ItemEntry {
        item: "P".into(),
        site: "S".into(),
        order_period_days: Some(Change::Set(days)),
        ..ItemEntry::default()
    })
}

#[test]
fn a_safety_stock_covers_the_late_days_or_loses_its_untouched_units() {
    let late = |units: &str, days| ItemFacts {
        safety_stock_qty: dec(units),
        late_days_p90: Some(days),
        ..item()
    };
    assert_eq!(too_little_stock(&late("0", 8)), stock("10"));
    assert_eq!(too_little_stock(&late("3", 8)), stock("13"));
    assert_eq!(too_little_stock(&late("3", 0)), Err(NoProposal::Unchanged));
    let parts = ItemFacts {
        whole_units: false,
        ..late("0", 8)
    };
    assert_eq!(too_little_stock(&parts), stock("9.6"));
    let untouched = |units: &str, untouched: &str| ItemFacts {
        safety_stock_qty: dec(units),
        untouched_units: dec(untouched),
        ..item()
    };
    assert_eq!(too_much_stock(&untouched("30", "20")), stock("10"));
    assert_eq!(too_much_stock(&untouched("30", "45")), stock("0"));
    assert_eq!(
        too_much_stock(&untouched("0", "45")),
        Err(NoProposal::NoSafetyStock)
    );
}

#[test]
fn a_purchase_with_late_deliveries_is_ordered_earlier() {
    let risky = ItemFacts {
        delivery_days_late_p90: Some(7),
        ..item()
    };
    let early = supply_risk(&risky).unwrap().order_early_days;
    assert_eq!(early, Some(Change::Set(7)));
    let same = ItemFacts {
        order_early_days: 7,
        ..risky.clone()
    };
    assert_eq!(supply_risk(&same), Err(NoProposal::Unchanged));
    let earlier = ItemFacts {
        order_early_days: 8,
        ..risky.clone()
    };
    assert_eq!(supply_risk(&earlier), Err(NoProposal::EarlyEnough));
    for supply in [SupplyType::Made, SupplyType::Transferred] {
        let other = ItemFacts {
            supply,
            ..risky.clone()
        };
        assert_eq!(supply_risk(&other), Err(NoProposal::NotBought));
    }
}

#[test]
fn the_order_period_makes_setup_and_holding_cost_equal() {
    let twenty = dec("20");
    let half = holding_cost(dec("75000"), twenty, 30).unwrap();
    assert_eq!(half.round_dp(2), dec("1232.88"));
    assert_eq!(lot_size(&made(), twenty), period(11));
    // An order of 5 days is the largest one.
    let most = |days: u32, present| ItemFacts {
        max_order_qty: Some(Decimal::from(days * 10)),
        order_period_days: Some(present),
        ..made()
    };
    assert_eq!(lot_size(&most(5, 2), twenty), period(5));
    assert_eq!(lot_size(&most(5, 5), twenty), Err(NoProposal::LargestOrder));
    let free = ItemFacts {
        unit_cost: Decimal::ZERO,
        ..made()
    };
    assert_eq!(lot_size(&free, twenty), Err(NoProposal::Unknown));
    let rare = ItemFacts {
        setup_cost: dec("1000000"),
        ..made()
    };
    assert_eq!(lot_size(&rare, twenty), period(366));
}

#[test]
fn a_value_that_the_run_did_not_store_has_its_own_reason() {
    let item = ItemFacts {
        daily_demand: None,
        ..item()
    };
    for proposal in [too_little_stock(&item), supply_risk(&item)] {
        assert_eq!(proposal, Err(NoProposal::DaysNotStored));
    }
}

#[test]
fn an_unstable_plan_gets_twice_the_period() {
    let present = |days| ItemFacts {
        order_period_days: days,
        ..item()
    };
    assert_eq!(unstable_plan(&present(Some(7))), period(14));
    assert_eq!(unstable_plan(&present(Some(0))), period(2));
    assert_eq!(
        unstable_plan(&present(Some(366))),
        Err(NoProposal::Unchanged)
    );
    assert_eq!(
        unstable_plan(&present(None)),
        Err(NoProposal::FixedQuantity)
    );
}

#[test]
fn a_reorder_point_ignores_every_proposed_setting() {
    let reorders = ItemFacts {
        reorder_point: true,
        late_days_p90: Some(3),
        delivery_days_late_p90: Some(3),
        ..made()
    };
    let bought = ItemFacts {
        supply: SupplyType::Bought,
        ..reorders.clone()
    };
    let all = [
        too_little_stock(&reorders),
        too_much_stock(&reorders),
        supply_risk(&bought),
        lot_size(&reorders, dec("20")),
        unstable_plan(&reorders),
    ];
    for proposal in all {
        assert_eq!(proposal, Err(NoProposal::ReorderPoint));
    }
    assert!(NoProposal::ReorderPoint.text().contains("reorder point"));
}
