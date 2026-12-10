//! Daemon runtime, browser lifecycle, and launch coordination.

#![allow(unused_imports)]
#[cfg(test)]
mod close_launch_tests;
mod daemon;
#[cfg(test)]
mod dispatch_runtime_tests;
#[cfg(test)]
mod route_host_tests;
pub(crate) use daemon::*;
mod capability;
pub(crate) use capability::*;
mod cdp_free_plan;
pub(crate) use cdp_free_plan::*;
mod remote_headed;
pub(crate) use remote_headed::*;
mod profile_lease;
pub(crate) use profile_lease::*;
mod recovery;
mod retained_launch;
pub(crate) use recovery::*;
mod launch;
pub(crate) use launch::*;
mod cdp_free_execute;
mod native_acquisition;
pub(crate) use cdp_free_execute::*;
mod navigation;
pub(crate) use navigation::*;
mod registered_adoption;
pub(crate) use registered_adoption::{
    handle_registered_orphan_adopt, preflight_registered_orphan, repair_chromiumq_session,
};
