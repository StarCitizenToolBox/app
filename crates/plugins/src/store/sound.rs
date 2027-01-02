//! `sound.*`: a short sound from the plugin's package.

use super::lock;
use super::shared::Link;
use crate::module::{Caller, Capability, ErrorKind, HostError, Module, Op, Risk, Text};
use crate::modules::{only_keys, text};
use serde_json::Value as Json;

/// Half a minute of uncompressed stereo.
const MOST: u64 = 6 << 20;

pub(super) struct Sound(pub Link);

impl Module for Sound {
    fn name(&self) -> &'static str {
        "sound"
    }

    fn capabilities(&self) -> Vec<Capability> {
        vec![Capability {
            name: "sound.play",
            describe: |params| {
                only_keys(params, &[])?;
                Ok(Text::new("sound_play"))
            },
            risk: |_| Risk::Low,
        }]
    }

    fn ops(&self) -> &'static [Op] {
        &[Op { name: "play", needs: Some("sound.play") }, Op { name: "stop", needs: Some("sound.play") }]
    }

    fn call(&self, op: &str, args: &Json, caller: &Caller) -> Result<Json, HostError> {
        let store = self.0.store()?;
        if op == "stop" {
            store.0.app.stop_sound(&caller.plugin);
            return Ok(Json::Null);
        }
        let name = text(args, "asset")?;
        let package = lock(&store.0.packages).get(&caller.plugin).cloned().and_then(Result::ok);
        let missing = || HostError::new(ErrorKind::Missing, format!("there is no {name:?} in the package's assets"));
        let package = package.ok_or_else(missing)?;
        if package.asset_size(name).ok_or_else(missing)? > MOST {
            return Err(HostError::new(ErrorKind::Limit, "a sound has at most 6 MB"));
        }
        let sound = package.asset(name).map_err(HostError::failed)?;
        let volume = args["volume"].as_f64().filter(|volume| volume.is_finite()).unwrap_or(1.0);
        store.0.app.play_sound(&caller.plugin, &sound, volume.clamp(0.0, 1.0) as f32)?;
        Ok(Json::Null)
    }
}
