//! The choices of the start in a request: a preset, the orders and the stock.
//!
//! The preset fills each value that the request leaves out. This happens before the rules of
//! `sim_core`, so they see complete settings.

use serde_json::{Map, Value, json};
use sim_core::registry::Place;
use sim_core::settings::{
    DEFAULT_DAYS, DEFAULT_PEAK_DAYS, DEFAULT_QUANTITY, GeneratedOrders, GeneratedStock, OrdersFrom,
    SettingFault, StartPreset, StockFrom,
};

/// The fields that belong to a load.
const SHAPE: [&str; 5] = [
    "peak_percent",
    "peak_day",
    "peak_length_days",
    "quantity_variation_percent",
    "top_items_percent",
];

/// The most days of sales that a run can have.
const MOST_SALES_DAYS: u32 = 4_382;

/// Two values of one object. The first one is at most the second one.
const PAIRS: [(&str, &str); 4] = [
    ("lines_per_order", "items"),
    ("min_qty", "max_qty"),
    ("min_cover_days", "max_cover_days"),
    ("min_stock_percent", "max_stock_percent"),
];

/// Moves the omitted value of a pair to the written one if the preset breaks their order.
///
/// So a user who writes one number never gets a fault about a number of the preset.
fn move_partners(filled: &mut Map<String, Value>, is_own: impl Fn(&str) -> bool) {
    for (low, high) in PAIRS {
        let number = |name: &str| filled.get(name).and_then(Value::as_u64);
        let (Some(least), Some(most)) = (number(low), number(high)) else {
            continue;
        };
        if least > most && is_own(low) != is_own(high) {
            let (omitted, value) = if is_own(low) {
                (high, least)
            } else {
                (low, most)
            };
            filled.insert(omitted.into(), json!(value));
        }
    }
}

/// The fields of a request that the reader checked.
pub(crate) struct Request<'a> {
    pub(crate) fields: &'a mut Map<String, Value>,
    /// Paths of the values that got a placeholder.
    pub(crate) placeholders: &'a [String],
    pub(crate) faults: &'a mut Vec<SettingFault>,
}

impl Request<'_> {
    fn is_wrong(&self, path: &str) -> bool {
        self.placeholders.iter().any(|known| known == path)
    }

    fn take(&mut self, place: Place) -> Option<Map<String, Value>> {
        match self.fields.remove(place.key()) {
            Some(Value::Object(object)) => Some(object),
            _ => None,
        }
    }

    fn text(&self, name: &str) -> Option<&str> {
        self.fields.get(name).and_then(Value::as_str)
    }

    /// Fills the omitted values of the start.
    ///
    /// Returns the fields that the user left out and whose default depends on another value.
    /// An object that does not belong to the choice is a fault, so no value is ignored.
    pub(crate) fn fill(mut self) -> Vec<&'static str> {
        let mut from_default = Vec::new();
        let generated = OrdersFrom::Generated.name();
        let orders = self.text("orders_from") == Some(generated);
        // A wrong source of the orders does not tell which stock belongs to it.
        let unknown_stock = self.fields.get("stock_from").is_none() && self.is_wrong("orders_from");
        if self.fields.get("stock_from").is_none() {
            let is_given = |name: &str| self.fields.contains_key(name);
            let stock = match self.text("orders_from") {
                // Without an object, the start knows whether the set has stock.
                Some("data_set") if is_given("generated_stock") => Some(StockFrom::Generated),
                Some("data_set") if is_given("stock_data_set") => Some(StockFrom::DataSet),
                Some("data_set") => None,
                _ if orders => Some(StockFrom::Generated),
                _ => Some(StockFrom::Live),
            };
            if let Some(stock) = stock {
                self.fields.insert("stock_from".into(), json!(stock));
            }
            from_default.push("stock_from");
        }
        let stock = self.text("stock_from") == Some(StockFrom::Generated.name());
        let preset = StartPreset::ALL
            .into_iter()
            .find(|preset| self.text("start_preset") == Some(preset.name()))
            .unwrap_or_default();
        let own_orders = self.take(Place::GeneratedOrders);
        let own_stock = self.take(Place::GeneratedStock);
        if orders {
            self.fields.insert("start_preset".into(), json!(preset));
            let own = own_orders.unwrap_or_default();
            let filled = self.fill_orders(preset, own, &mut from_default);
            let key = Place::GeneratedOrders.key();
            self.fields.insert(key.into(), Value::Object(filled));
        } else if !self.is_wrong("orders_from") {
            let mut names = Vec::new();
            names.extend(self.fields.remove("start_preset").map(|_| "start_preset"));
            names.extend(own_orders.map(|_| Place::GeneratedOrders.key()));
            for name in names {
                let message = "is possible only with orders_from generated";
                self.faults.push(SettingFault::new(name, message));
            }
        } else {
            self.fields.remove("start_preset");
        }
        if stock {
            let mut filled = object(&GeneratedStock::default());
            let own = own_stock.unwrap_or_default();
            filled.extend(own.clone());
            move_partners(&mut filled, |name| own.contains_key(name));
            let key = Place::GeneratedStock.key();
            self.fields.insert(key.into(), Value::Object(filled));
        } else if own_stock.is_some() && !unknown_stock && !self.is_wrong("stock_from") {
            let message = "is possible only with stock_from generated";
            let name = Place::GeneratedStock.key();
            self.faults.push(SettingFault::new(name, message));
        }
        from_default
    }

    fn fill_orders(
        &mut self,
        preset: StartPreset,
        own: Map<String, Value>,
        from_default: &mut Vec<&'static str>,
    ) -> Map<String, Value> {
        let days = self.fields.get("days").and_then(Value::as_u64);
        let days = days.and_then(|days| u32::try_from(days).ok());
        // A wrong number of days has its own fault.
        let days = days.unwrap_or(DEFAULT_DAYS).clamp(1, MOST_SALES_DAYS);
        let own_days = own.get("sales_days").and_then(Value::as_u64);
        let own_days = own_days.and_then(|days| u32::try_from(days).ok());
        let sales_days = own_days.unwrap_or(days);
        let mut fault = |name: &str, message: &str| {
            let field = format!("{}.{name}", Place::GeneratedOrders.key());
            self.faults.push(SettingFault::new(field, message));
        };
        let range = own.contains_key("min_qty") || own.contains_key("max_qty");
        let load = own.contains_key("load_percent");
        let mut filled = object(&GeneratedOrders::new(preset, sales_days));
        if range && load {
            let message = "is not possible together with min_qty or max_qty";
            fault("load_percent", message);
        }
        if range {
            // One form replaces the complete other form of the preset.
            for name in SHAPE.into_iter().chain(["load_percent"]) {
                filled.insert(name.into(), Value::Null);
            }
            filled.insert("min_qty".into(), json!(DEFAULT_QUANTITY.0));
            filled.insert("max_qty".into(), json!(DEFAULT_QUANTITY.1));
        } else if load && filled["load_percent"].is_null() {
            let other = object(&GeneratedOrders::new(StartPreset::Steady, sales_days));
            for name in SHAPE.into_iter().chain(["min_qty", "max_qty"]) {
                filled.insert(name.into(), other[name].clone());
            }
        }
        if filled["load_percent"].is_null() && !load {
            for name in SHAPE.into_iter().filter(|name| own.contains_key(*name)) {
                fault(name, "is possible only with load_percent");
            }
        }
        let mut own = own;
        if range {
            // The values of the other form already have a fault.
            for name in SHAPE.into_iter().chain(["load_percent"]) {
                own.remove(name);
            }
        }
        let has_load = !filled["load_percent"].is_null() || own.contains_key("load_percent");
        if !has_load {
            for name in SHAPE {
                own.remove(name);
            }
        }
        let written = |name: &str| own.contains_key(name);
        let (peak_day, peak_length) = (written("peak_day"), written("peak_length_days"));
        for name in ["min_days", "sales_days"] {
            if !written(name) {
                from_default.push(match name {
                    "min_days" => "generated_orders.min_days",
                    _ => "generated_orders.sales_days",
                });
            }
        }
        filled.extend(own.clone());
        move_partners(&mut filled, |name| own.contains_key(name));
        if filled["peak_percent"].as_u64().is_some_and(|n| n > 100) {
            if !peak_day {
                filled.insert("peak_day".into(), json!(sales_days / 2));
                from_default.push("generated_orders.peak_day");
            }
            if !peak_length {
                filled.insert("peak_length_days".into(), json!(DEFAULT_PEAK_DAYS));
            }
        } else {
            // A written value stays, and the rules of the run refuse it.
            for (name, written) in [("peak_day", peak_day), ("peak_length_days", peak_length)] {
                if !written {
                    filled.insert(name.into(), Value::Null);
                }
            }
        }
        filled
    }
}

fn object(settings: &impl serde::Serialize) -> Map<String, Value> {
    match serde_json::to_value(settings) {
        Ok(Value::Object(fields)) => fields,
        other => unreachable!("the settings of a generator are an object: {other:?}"),
    }
}
