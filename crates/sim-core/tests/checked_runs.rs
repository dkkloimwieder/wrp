//! Run only after the owner reviews the rules.
#[path = "common/checked_trial.rs"]
mod checked_trial;
#[path = "common/checker/mod.rs"]
pub mod checker;
mod common;
use checker::{Floor, Report, Watch};
use mrp_core::{
    CombineStart, DemandRef, EnabledSupply, PlanningResult, Requirement, SupplyRef, SupplyType,
    plan,
};
use sim_core::{
    engine::{Loss, NoObserver, RandomEvents},
    fixture::{
        date,
        follow::{Change, follow_change},
        plant::{PlantInputs, case_a, case_b, case_c, case_c_with_safety_stock, case_d},
    },
    random::Trial,
    settings::Events,
};
type Error = Box<dyn std::error::Error>;
/// Counts all runs of one group and fails at its end.
#[derive(Default)]
struct Total {
    runs: usize,
    failed: usize,
    report: Report,
}
impl Total {
    fn add(&mut self, name: &str, report: Report) {
        self.runs += 1;
        let bad: Vec<_> = report.counts.iter().filter(|(_, c)| c.1 > 0).collect();
        if !bad.is_empty() {
            self.failed += 1;
            println!("VIOLATIONS {name} {bad:?}");
        }
        self.report.merge(report);
    }
    fn end(&self) {
        println!("runs {} with violations {}", self.runs, self.failed);
        println!("{}", self.report.text());
        assert_eq!(self.failed, 0, "checker found violations")
    }
}
use checked_trial::trial;
#[test]
#[ignore = "runs only on order"]
fn plants() -> Result<(), Error> {
    let mut total = Total::default();
    for spec in [case_a(), case_b(), case_c(), case_d()] {
        for days in [1, 7] {
            for release in [0, 7] {
                let mut input = spec.inputs()?;
                let p = &mut input.settings.policies[0];
                p.replan_days = days;
                p.schedule_days = Some(1);
                p.release_days = Some(release);
                let name = format!("{} every {days} release {release}", spec.name);
                total.add(&name, trial(&input, name.clone(), None)?);
            }
        }
    }
    total.end();
    Ok(())
}
#[test]
#[ignore = "runs only on order"]
fn random() -> Result<(), Error> {
    use common::random_plant::{all_events, plant, whole_plant, with_capacity};
    let mut total = Total::default();
    for whole in [false, true] {
        for seed in 0..if whole { 15 } else { 250 } {
            let random = RandomEvents::new(Trial { seed, number: 1 }, &all_events())?;
            for capacity in [false, true] {
                for events in [None, Some(&random)] {
                    let (mut plant, mut options) = if whole {
                        whole_plant(seed)
                    } else {
                        plant(seed)
                    };
                    if capacity {
                        with_capacity(&mut plant)
                    }
                    if whole {
                        options.short_production = capacity == (seed % 2 == 0);
                    }
                    options.events = events;
                    let prepared = plant.prepare(&options);
                    let watch = Watch::default();
                    {
                        let mut a = watch.0.borrow_mut();
                        a.label = format!(
                            "run seed {seed} whole {whole} capacity {capacity} events {} trial 1",
                            events.is_some()
                        );
                        a.names = plant.names.clone();
                        a.quiet = events.is_none();
                    }
                    let mut floor = Floor::new(NoObserver, watch.clone(), &plant.world());
                    floor.factory(&prepared.factory, options.scope);
                    floor.random_parts = events.and_then(|_| all_events().part_use_pct);
                    plant.run_with(&options, &mut prepared.planner(watch.clone()), &mut floor)?;
                    let mut audit = watch.0.borrow_mut();
                    let report = std::mem::take(&mut audit.report);
                    total.add(&audit.label, report);
                }
            }
        }
    }
    total.end();
    Ok(())
}
fn real_job(p: &PlanningResult, r: &Requirement) -> bool {
    p.peggings
        .iter()
        .filter(|x| x.requirement_id == r.id)
        .any(|x| match &x.supply {
            SupplyRef::External {
                supply_type: SupplyType::WorkOrder,
                ..
            } => true,
            SupplyRef::Planned(id) => p.requirements.iter().any(|part| {
                part.enables_supply == Some(EnabledSupply::PlannedOrder(*id)) && real_job(p, part)
            }),
            _ => false,
        })
}
fn firm(add: Option<u32>) -> Result<PlantInputs, Error> {
    let mut spec = case_c_with_safety_stock();
    spec.days = 70;
    if let Some(day) = add {
        spec.sale("pump", 4, day);
    }
    let mut input = spec.inputs()?;
    input.inputs.snapshot.combine_start = CombineStart::Fixed;
    let p = &mut input.settings.policies[0];
    p.replan_days = 1;
    p.schedule_days = Some(1);
    p.release_days = Some(7);
    p.combine_start = Some(CombineStart::Fixed);
    p.capacity_period_days = Some(1);
    Ok(input)
}
#[test]
#[ignore = "runs only on order"]
fn cases_a_to_h() -> Result<(), Error> {
    let mut total = Total::default();
    let input = firm(None)?;
    total.add("a h", trial(&input, "a h".into(), None)?);
    let new = || RandomEvents::new(Trial { seed: 1, number: 1 }, &Events::default());
    let mut early = new()?;
    early.early_job = Some("shaft".into());
    let mut late = new()?;
    late.late_purchase = Some(("steel".into(), 5));
    let scrap = new()?.with_losses(vec![Loss {
        item: "shaft".into(),
        site: "main".into(),
        job: 1,
        operation: 0,
        units: 1.into(),
    }]);
    for (name, event) in [("c", early), ("d", late), ("e", scrap)] {
        total.add(name, trial(&input, name.into(), Some(&event))?);
    }
    let mut spec = case_c_with_safety_stock();
    spec.days = 70;
    let mut cases = vec![
        (Change::Move(1), None),
        (Change::Move(3), None),
        (Change::Add(date(7)), Some(65)),
        (Change::Add(date(7)), Some(39)),
    ];
    let base = follow_change(&input, &spec.sale_names(), Change::None)?;
    for real in [false, true] {
        'days: for s in base.inputs.iter().skip(7) {
            let p = plan(s)?;
            let mut sales: Vec<_> = p
                .requirements
                .iter()
                .filter(|x| matches!(x.demand, DemandRef::SalesOrderLine(_)))
                .collect();
            sales.sort_by_key(|x| x.need_date);
            for sale in sales.into_iter().rev() {
                if real_job(&p, sale) == real {
                    cases.push((Change::Cancel(s.snapshot_date, sale.need_date), None));
                    break 'days;
                }
            }
        }
    }
    assert_eq!(cases.len(), 6);
    for (change, add) in cases {
        let input = firm(add)?;
        let name = format!("{change:?} {add:?}");
        total.add(
            &name,
            checked_trial::changed(&input, name.clone(), None, change)?,
        );
    }
    total.end();
    Ok(())
}
