//! Start data of cases whose item settings change the planner.

use std::sync::Arc;

use cost_core::standard_costs;
use mrp_core::horizon::calculation_horizon;
use sim_core::demand::{AverageDemand, average_demand};
use sim_core::input::{PlanningInputs, StartData, changed_inputs, changes_inputs};
use sim_core::item_settings::{self, ItemContext};
use sim_core::settings::RunSettings;

use super::{Options, Plant};

impl Plant {
    /// Facts about the stored items.
    pub fn context(&self) -> ItemContext {
        let input = self.with_operations(self.prices());
        let costs = standard_costs(&self.catalog, &input).unwrap();
        ItemContext::new(&self.catalog, &costs).unwrap()
    }

    /// The inputs of the planner without a change.
    pub fn inputs(&self) -> PlanningInputs {
        self.prepare(&Options::default()).inputs
    }

    pub fn demand(&self, settings: &RunSettings) -> AverageDemand {
        average_demand(&self.inputs(), &self.context(), settings).unwrap()
    }

    /// Applies the item settings of every policy, as the start of a run does.
    pub fn changed(&self, settings: RunSettings) -> StartData {
        let basis = self.costs(&settings);
        let mut data = self.start(settings, basis);
        data.context = self.context();
        let demand = self.demand(&data.settings);
        for condition in &mut data.conditions {
            condition.demand = demand.clone();
        }
        let base = Arc::clone(&data.bases[0]);
        for start in &mut data.cases {
            let policy = &data.settings.policies[start.case.policy];
            let condition = &data.settings.conditions[start.case.condition];
            if !changes_inputs(policy, condition) {
                continue;
            }
            let seed = data.settings.seed;
            let changed = changed_inputs(
                &base,
                policy,
                condition,
                seed,
                (&data.context, &demand),
                &data.vendors,
            );
            let (inputs, changes) = match changed {
                Ok(changed) => changed,
                Err(error) => {
                    start.fault = Some(error.to_string());
                    continue;
                }
            };
            start.item_changes = changes;
            for (day, horizon) in Arc::make_mut(&mut start.horizons) {
                let days = u64::from(policy.display_horizon_days);
                let display = *day + chrono::Days::new(days);
                let needed = calculation_horizon(&inputs.snapshot, *day, display).unwrap();
                *horizon = needed.max(*horizon);
            }
        }
        data.warnings = item_settings::warnings(
            &data.settings,
            &data.cases,
            &data.bases,
            &data.conditions,
            &data.context,
        );
        data
    }
}
