//! Independent item values at the policy limit.

mod common;
use common::PlantBuilder;
use rust_decimal::Decimal;
use serde_json::json;
use sim_core::fixture::settings;
use sim_core::item_settings::apply;
use sim_core::world::Opening;

#[test]
fn one_thousand_individual_safety_stocks() -> Result<(), Box<dyn std::error::Error>> {
    let mut builder = PlantBuilder::new(30);
    let mut items = Vec::new();
    for n in 1..=1000 {
        let node = builder.item(&n.to_string());
        builder.catalog.buy(&node, 1);
        items.push(
            json!({"item": n.to_string(),"site":"site","safety_stock_qty":{"set":n.to_string()}}),
        );
    }
    let plant = builder.build(Opening::default());
    let mut run = settings(12, &["base"]);
    run.policies[0].item_settings = serde_json::from_value(json!({"items":items}))?;
    run.validate(1)?;
    let mut inputs = plant.inputs();
    apply(
        &mut inputs,
        &run.policies[0],
        &plant.context(),
        &plant.demand(&run),
    )?;
    assert_eq!(inputs.snapshot.policies.len(), 1000);
    for item in inputs.snapshot.policies {
        assert_eq!(item.safety_stock_qty, item.item_id.0.parse::<Decimal>()?);
    }
    items.push(json!({"item":"1001","site":"site","safety_stock_qty":{"set":"1001"}}));
    run.policies[0].item_settings = serde_json::from_value(json!({"items":items}))?;
    let error = run.validate(1).err().ok_or("accepted 1001 items")?;
    assert!(
        error
            .setting_faults()
            .iter()
            .any(|fault| fault.message == "must have at most 1000 entries")
    );
    Ok(())
}
