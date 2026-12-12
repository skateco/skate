mod admin_session;
mod admission;
mod api;
mod apply;
mod config;
mod create;
mod delete;
mod node_client;
mod node_spec;
mod refresh;
mod report;
mod scheduler;
mod skate;
mod skatelet;
mod util;

mod get;
mod state;
mod storage;

mod config_cmd;
mod controllers;
mod cordon;
mod cron;
mod describe;
mod drain;
mod logs;
mod object_list_item;
mod oci;
mod spec;
mod template;

mod cluster;
pub mod deps;
pub mod errors;
mod exec;
mod gateway_session;
mod github;
mod host_key;
mod move_signer;
mod node_shell;
mod rollout;
pub mod sind;
pub(crate) mod supported_resources;
mod test_helpers;
mod top;
mod transfer_probe;
mod ui;
mod upgrade;
mod validation;
mod volume_move;
mod write_lease;

pub use skate::AllDeps;
pub use skate::skate;
pub use skatelet::skatelet;

use shadow_rs::shadow;
shadow!(build);
