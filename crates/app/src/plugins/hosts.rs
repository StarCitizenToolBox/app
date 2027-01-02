//! `hosts`: which addresses the app wrote into the system's hosts file, and
//! which would be better. Only reads; `set-hosts` writes.

use sctoolbox_core::reach;
use sctoolbox_elevate::hosts::{self, Host};
use sctoolbox_plugins::module::{Caller, Capability, HostError, Module, Op, Risk, Text};
use sctoolbox_plugins::modules::only_keys;
use sctoolbox_plugins::places::App;
use serde::Deserialize;
use serde_json::{Value as Json, json};
use std::path::PathBuf;
use std::sync::Arc;

pub struct Hosts(pub Arc<dyn App>);

/// The system's own.
fn file() -> PathBuf {
    if cfg!(windows) {
        let windows = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        windows.join(r"System32\drivers\etc\hosts")
    } else {
        "/etc/hosts".into()
    }
}

impl Module for Hosts {
    fn name(&self) -> &'static str {
        "hosts"
    }

    fn capabilities(&self) -> Vec<Capability> {
        vec![Capability {
            name: "hosts.check",
            describe: |params| {
                only_keys(params, &[])?;
                Ok(Text::new("hosts_check"))
            },
            risk: |_| Risk::Low,
        }]
    }

    fn ops(&self) -> &'static [Op] {
        const NEEDS: Option<&str> = Some("hosts.check");
        &[
            Op { name: "entries", needs: NEEDS },
            Op { name: "fastest", needs: NEEDS },
            Op { name: "reveal", needs: NEEDS },
        ]
    }

    fn call(&self, op: &str, args: &Json, caller: &Caller) -> Result<Json, HostError> {
        match op {
            "entries" => {
                let text = match std::fs::read(file()) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                    text => text.map_err(HostError::failed)?,
                };
                Ok(json!(hosts::read(&text)))
            }
            "fastest" => {
                // Only the sites that can be written down.
                let host = Host::deserialize(&args["host"]).map_err(|error| HostError::invalid(error.to_string()))?;
                Ok(match reach::fastest(host.name()) {
                    Some((ip, time)) => json!({ "ip": ip, "ms": time.as_millis() as u64 }),
                    None => Json::Null,
                })
            }
            _ => {
                if !caller.pressed {
                    return Err(HostError::denied("only right after the user pressed something"));
                }
                self.0.reveal(file());
                Ok(Json::Null)
            }
        }
    }
}
