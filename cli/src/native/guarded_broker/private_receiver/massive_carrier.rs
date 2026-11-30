//! Validates one inherited bootstrap against a separately admitted original attempt.

use serde::Deserialize;

use super::massive_signup::Attempt;

mod tests;

const VERSION: &str = "massive-private-attempt/v1";
const MAX_BOOTSTRAP_BODY: usize = 8 * 1024;
const MAX_SAFE_EPOCH_MILLIS: u64 = (1 << 53) - 1;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Bootstrap {
    version: String,
    context: Context,
    peer_instance_binding_hex: String,
    deadline_epoch_ms: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Context {
    attempt_ref: String,
    origin: String,
    profile_ref: String,
    target_ref: String,
    generation: String,
    deadline_ref: String,
}

/// The caller supplies the complete record through EOF and the original owner inputs.
/// A match only checks correlation and never constructs owner authority.
fn matches_bootstrap(record: &[u8], expected: &Attempt<'_>, deadline_epoch_ms: u64) -> bool {
    if !expected.is_valid() || !(1..=MAX_SAFE_EPOCH_MILLIS).contains(&deadline_epoch_ms) {
        return false;
    }
    let Some((prefix, body)) = record.split_first_chunk::<4>() else {
        return false;
    };
    if body.is_empty()
        || body.len() > MAX_BOOTSTRAP_BODY
        || u32::from_be_bytes(*prefix) as usize != body.len()
    {
        return false;
    }
    let Ok(record) = serde_json::from_slice::<Bootstrap>(body) else {
        return false;
    };

    record.version == VERSION
        && record.deadline_epoch_ms == deadline_epoch_ms
        && record.peer_instance_binding_hex == hex::encode(expected.peer_binding)
        && record.context.attempt_ref == expected.attempt
        && record.context.origin == expected.origin
        && record.context.profile_ref == expected.profile
        && record.context.target_ref == expected.target
        && record.context.generation == expected.generation
        && record.context.deadline_ref == expected.deadline
}
