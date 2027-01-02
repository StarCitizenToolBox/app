//! A plugin's slider. As with its fields, what the user sets is kept here, so
//! the knob follows the pointer at once; the plugin is told and may set another.

use super::draw::{Draw, disabled};
use crate::state::Main;
use rune::{El, row};
use rune_kit::Slider;
use sctoolbox_plugins::tree::Node;
use serde_json::json;
use std::collections::VecDeque;

#[derive(Default)]
pub struct Knob {
    value: f64,
    given: Option<f64>,
    /// What the plugin was told and hasn't answered yet.
    told: VecDeque<f64>,
}

impl Knob {
    pub fn give(&mut self, value: f64) {
        if self.given == Some(value) {
            return;
        }
        self.given = Some(value);
        // Its answer to a moment ago is no wish of its own.
        if let Some(at) = self.told.iter().position(|told| *told == value) {
            self.told.drain(..=at);
        } else {
            self.value = value;
        }
    }

    /// Whether that is something new.
    fn set(&mut self, value: f64) -> bool {
        if self.value == value {
            return false;
        }
        self.value = value;
        self.told.push_back(value);
        if self.told.len() > 100 {
            self.told.pop_front();
        }
        true
    }
}

/// The nearest step from the lowest value on, as a script would write it.
fn stepped(value: f32, [low, high]: [f64; 2], step: f64) -> f64 {
    let value = f64::from(value).clamp(low, high);
    let value = if step > 0.0 { (low + ((value - low) / step).round() * step).min(high) } else { value };
    (value * 1e6).round() / 1e6
}

impl Draw<'_> {
    pub fn slider(&self, node: &Node) -> El {
        let key = node.text("key").to_string();
        let low = node.amount("min").unwrap_or(0.0);
        let high = node.amount("max").unwrap_or(1.0).max(low + 1e-6);
        let step = node.amount("step").unwrap_or(0.0).max(0.0);
        let value = self.open.knobs.get(&key).map_or(low, |knob| knob.value).clamp(low, high);
        let (change, done) = (self.press(node, "onChange"), self.press(node, "onDone"));
        let id = self.id.clone();
        let slider = Slider::new(format!("slider-{key}"), value as f32)
            .range(low as f32..=high as f32)
            .keyboard_step(if step > 0.0 { step } else { (high - low) / 20.0 } as f32)
            .label(node.text("label"))
            .hide_label()
            .disabled(node.flag("disabled"))
            .fill()
            .on_change(move |app: &mut Main, value, over| {
                let value = stepped(value, [low, high], step);
                let open = app.plugins.open.get_mut(&*id);
                let new = open.is_some_and(|open| open.knobs.entry(key.clone()).or_default().set(value));
                if new {
                    change(app, vec![json!(value)]);
                }
                if over {
                    done(app, vec![json!(value)]);
                }
            });
        let slider = match node.text("valueText") {
            "" => slider,
            text => slider.value_text(text),
        };
        let slider = slider.build(self.k);
        let frame = row().w_full().min_w(0.0).shrink().h(32.0).center_y();
        disabled(frame.child(slider), node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_answers_dont_pull_the_knob_back() {
        let mut knob = Knob::default();
        knob.give(1.0);
        assert!(knob.set(2.0) && knob.set(3.0) && !knob.set(3.0));
        knob.give(2.0);
        assert_eq!(knob.value, 3.0);
        knob.give(3.0);
        assert_eq!(knob.value, 3.0);
        // Its own wish, also for a value from before.
        knob.give(2.0);
        assert_eq!(knob.value, 2.0);
    }

    #[test]
    fn steps_start_at_the_lowest_value() {
        assert_eq!(stepped(2.4, [1.0, 4.0], 1.0), 2.0);
        assert_eq!(stepped(0.32, [0.0, 1.0], 0.1), 0.3);
        assert_eq!(stepped(9.9, [1.0, 10.0], 4.0), 9.0);
        assert_eq!(stepped(400.0, [0.0, 300.0], 7.0), 300.0);
    }
}
