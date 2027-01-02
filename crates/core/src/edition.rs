//! The two editions, as v3 had them: MSE is the package from the Microsoft
//! Store, DEV all that is given out otherwise (installer, portable, Linux).
//!
//! Both have the same program, which asks Windows whether it is in a package.
//! They keep their data apart, have versions of their own in `version.json`,
//! and only DEV says so beside its name.

use std::sync::LazyLock;

static FAMILY: LazyLock<Option<String>> = LazyLock::new(sctoolbox_elevate::package_family);

/// The name Windows has for the Store's package, and for its folder.
pub fn family() -> Option<&'static str> {
    FAMILY.as_deref()
}

/// Whether this is MSE.
pub fn is_store() -> bool {
    family().is_some()
}

/// What comes after the program's name.
pub fn mark() -> &'static str {
    if is_store() { "" } else { " DEV" }
}

/// What servers are told, as by v3.
pub fn user_agent() -> String {
    format!("SCToolBox/{}{}", env!("CARGO_PKG_VERSION"), mark())
}
