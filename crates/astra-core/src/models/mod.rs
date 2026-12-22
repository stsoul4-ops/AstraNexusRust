pub mod account;
pub mod channel;
pub mod message;
pub mod server;
pub mod sync;
pub mod user;

pub use account::*;
pub use channel::*;
pub use message::*;
pub use server::*;
pub use sync::*;
pub use user::*;

pub(crate) fn de_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + serde::Deserialize<'de>,
{
    use serde::Deserialize;
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

pub(crate) fn first_non_empty(candidates: impl IntoIterator<Item = Option<String>>) -> String {
    candidates
        .into_iter()
        .flatten()
        .find(|s| !s.is_empty())
        .unwrap_or_default()
}

pub(crate) fn first_non_empty_opt(
    candidates: impl IntoIterator<Item = Option<String>>,
) -> Option<String> {
    candidates.into_iter().flatten().find(|s| !s.is_empty())
}

pub(crate) fn pick_non_empty_vec<T>(primary: Vec<T>, fallback: Vec<T>) -> Vec<T> {
    if !primary.is_empty() {
        primary
    } else {
        fallback
    }
}
