//! Independent item values in a large policy.

mod common;
use common::PlantBuilder;
use rust_decimal::Decimal;
use serde_json::json;
use sim_core::fixture::settings;
use sim_core::item_settings::apply;
use sim_core::world::Opening;

#[test]
fn ten_thousand_individual_safety_stocks() -> Result<(), Box<dyn std::error::Error>> {
    let mut builder = PlantBuilder::new(30);
    let mut items = Vec::new();
    for n in 1..=10_000 {
        let node = builder.item(&n.to_string());
        builder.catalog.buy(&node, 1);
        items.push(
            json!({"item": n.to_string(),"site":"site","safety_stock_qty":{"set":n.to_string()}}),
        );
    }
    let plant = builder.build(Opening::default());
    let mut run = settings(12, &["base"]);
    let mut inputs = plant.inputs();
    let context = plant.context();
    let started = std::time::Instant::now();
    run.policies[0].item_settings = serde_json::from_value(json!({"items":items}))?;
    run.validate(1)?;
    apply(&mut inputs, &run.policies[0], &context, &Default::default())?;
    assert_eq!(inputs.snapshot.policies.len(), 10_000);
    for item in inputs.snapshot.policies {
        assert_eq!(item.safety_stock_qty, item.item_id.0.parse::<Decimal>()?);
    }
    assert!(
        started.elapsed().as_secs() < 5,
        "checking and applying 10,000 entries took {:?}",
        started.elapsed()
    );
    Ok(())
}
