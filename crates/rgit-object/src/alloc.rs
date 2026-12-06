// SPDX-License-Identifier: MIT

//! `GIT_ALLOC_LIMIT`: the largest single buffer an object may be read
//! into.
//!
//! git's test suite sets `GIT_ALLOC_LIMIT` to prove that large objects are
//! streamed instead of being held in memory: any attempt to allocate more
//! than the limit is fatal. rgit checks the limit where whole objects are
//! read into memory (loose objects, pack entries, objects arriving in a
//! pack stream). Paths that stream never ask.
//!
//! The value takes the unit suffixes `k`, `m` and `g`; `0`, an empty
//! value or an unset variable mean no limit. The host sets the limit with
//! [`set_limit`]; the library does not read the environment.

use std::sync::OnceLock;

use crate::messages;

/// The environment variable.
pub const ALLOC_LIMIT_ENV: &str = "GIT_ALLOC_LIMIT";

/// A buffer would exceed `GIT_ALLOC_LIMIT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{}", messages::attempting_to_allocate(.size, .limit))]
pub struct AllocLimitError {
    /// The size asked for.
    pub size: u64,
    /// The limit.
    pub limit: u64,
}

/// Parse a `GIT_ALLOC_LIMIT` value: a number with an optional `k`, `m` or
/// `g` suffix (any case). `None` for no limit (empty, `0`) and for values
/// that do not parse.
pub fn parse_limit(value: &str) -> Option<u64> {
    let value = value.trim();
    let (num, mult) = match value.as_bytes().last() {
        Some(b'k' | b'K') => (&value[..value.len() - 1], 1u64 << 10),
        Some(b'm' | b'M') => (&value[..value.len() - 1], 1 << 20),
        Some(b'g' | b'G') => (&value[..value.len() - 1], 1 << 30),
        _ => (value, 1),
    };
    let n = num.parse::<u64>().ok()?.checked_mul(mult)?;
    (n > 0).then_some(n)
}

static LIMIT: OnceLock<Option<u64>> = OnceLock::new();

/// Set the limit for this process; `None` means no limit. Only the first
/// call has an effect; it returns whether it was that call.
///
/// The library never reads `GIT_ALLOC_LIMIT` itself: without this call
/// there is no limit. The command line calls it once at startup with
/// [`limit_from_env_value`] of the variable, so git's test suite can
/// prove that large objects are streamed. The setting is process-wide on
/// purpose: it is a test switch, and checking it costs one atomic load.
///
/// ```
/// use rgit_object::alloc;
/// alloc::set_limit(alloc::limit_from_env_value(Some("1k")));
/// assert!(alloc::check(2048).is_err());
/// ```
pub fn set_limit(limit: Option<u64>) -> bool {
    LIMIT.set(limit).is_ok()
}

/// The limit a `GIT_ALLOC_LIMIT` value means (`None` for an unset
/// variable, see [`parse_limit`]).
pub fn limit_from_env_value(value: Option<&str>) -> Option<u64> {
    value.and_then(parse_limit)
}

/// The limit set with [`set_limit`], if any.
pub fn limit() -> Option<u64> {
    LIMIT.get().copied().flatten()
}

/// Check that a buffer of `size` bytes may be allocated.
pub fn check(size: u64) -> Result<(), AllocLimitError> {
    match limit() {
        Some(limit) if size > limit => Err(AllocLimitError { size, limit }),
        _ => Ok(()),
    }
}

/// Check the buffer for an object's content of `size` bytes. git keeps a
/// terminating NUL after the content, so the buffer is one byte larger
/// (and that is the size its message names).
pub fn check_object(size: u64) -> Result<(), AllocLimitError> {
    check(size.saturating_add(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits() {
        assert_eq!(parse_limit("1500k"), Some(1_536_000));
        assert_eq!(parse_limit("1m"), Some(1 << 20));
        assert_eq!(parse_limit("2G"), Some(2 << 30));
        assert_eq!(parse_limit("0"), None);
        assert_eq!(parse_limit(""), None);
        assert_eq!(parse_limit("x"), None);
        let e = AllocLimitError {
            size: 1_500_001,
            limit: 1 << 20,
        };
        assert_eq!(
            e.to_string(),
            "attempting to allocate 1500001 over limit 1048576"
        );
    }
}
