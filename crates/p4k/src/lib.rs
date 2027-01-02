//! The native module `p4k`: what is in Data.p4k and in its database
//! (DataCore), for plugins.
//!
//! An archive has more than a million files and a database 80,000 records:
//! they stay here. A plugin asks for a listing, filtered and sorted, gets a
//! number for it and how long it is, and then only the rows in sight. What a
//! file shows, a text, a picture, a sound or a model, goes to the page without passing
//! through the script (`Caller::keep`).

mod archive;
mod convert;
mod database;
mod models;
mod module;
mod shelf;
mod sounds;

pub use module::P4k;
