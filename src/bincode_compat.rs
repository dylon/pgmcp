//! bincode 1.x-compatible encoding over `bincode-next`.
//!
//! The original `bincode` is unmaintained with no fixed version
//! (RUSTSEC-2025-0141): it was abandoned after a doxxing and harassment
//! incident, and its own 3.0.0 is a *tombstone* release shipping only a README
//! and a `lib.rs` containing a single compiler error. The advisory can only be
//! closed by leaving the crate, so this module reproduces the bincode 1.x API
//! this codebase used, on top of the maintained `bincode-next` fork.
//!
//! # Persisted encoding
//!
//! The remaining bincode-backed PostgreSQL payload is a topic dendrogram. Its
//! historical bincode 1.x entry point used the standard varint configuration:
//!
//! | Old call | Encoding | Written to | Equivalent here |
//! |---|---|---|---|
//! | `bincode::DefaultOptions::new().serialize` | **varint** | `topic_dendrograms.dendrogram_blob` | [`serialize_varint`] / [`deserialize_varint`] (`config::standard()`) |
//!
//! CPG cache rows formerly used bincode's fixed-width legacy configuration.
//! They now use the versioned, project-owned format in [`crate::cpg::cache`].
//! The builder signature changed with that migration, so old rows are stale and
//! are rebuilt instead of decoded. Keeping an unused fixed-width compatibility
//! API would therefore imply support for a format that is intentionally retired.
//!
//! # The mapping was measured, not assumed
//!
//! A probe crate depending on bincode 1.3 and `bincode-next` 3 simultaneously
//! encoded the same values through both and compared bytes:
//!
//! - bincode 1.x `DefaultOptions` == `bincode-next` `config::standard()`,
//!   varint-for-varint (e.g. `300u64` encodes to `[251, 44, 1]` in both)
//!
//! The tests at the bottom of this file pin those byte strings permanently, so a
//! future implementation change cannot quietly invalidate rows already stored.

use serde::Serialize;
use serde::de::DeserializeOwned;

/// Unified encode/decode failure, standing in for bincode 1.x's single
/// `bincode::Error`.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("bincode encode error: {0}")]
    Encode(#[from] bincode::error::EncodeError),
    #[error("bincode decode error: {0}")]
    Decode(#[from] bincode::error::DecodeError),
}

/// Varint encoding — what bincode 1.x's `DefaultOptions` produced.
///
/// Use for `topic_dendrograms.dendrogram_blob`. Equivalent to the old
/// `bincode::DefaultOptions::new().serialize(..)`.
pub fn serialize_varint<T: Serialize>(value: &T) -> Result<Vec<u8>, Error> {
    Ok(bincode::serde::encode_to_vec(
        value,
        bincode::config::standard(),
    )?)
}

/// Inverse of [`serialize_varint`].
pub fn deserialize_varint<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, Error> {
    let (value, _read): (T, usize) =
        bincode::serde::decode_from_slice(bytes, bincode::config::standard())?;
    Ok(value)
}

#[cfg(test)]
mod wire_format_pins {
    use super::*;

    /// `standard()` must stay varint: this is what
    /// `topic_dendrograms.dendrogram_blob` rows were written with, via the old
    /// `DefaultOptions`. The `300u64` case is the discriminating one — fixint
    /// would emit eight bytes here, varint emits three.
    #[test]
    fn standard_is_varint() {
        assert_eq!(serialize_varint(&1u64).expect("u64"), [1]);
        assert_eq!(serialize_varint(&300u64).expect("u64"), [251, 44, 1]);
        assert_eq!(
            serialize_varint(&vec![1u8, 2, 3]).expect("vec"),
            [3, 1, 2, 3]
        );
    }

    #[test]
    fn standard_encoding_round_trips_structured_values() {
        let value = (String::from("pgmcp"), 42u64, vec![-1i32, 0, 1], Some(7u8));

        let encoded = serialize_varint(&value).expect("standard encode");
        assert_eq!(
            deserialize_varint::<(String, u64, Vec<i32>, Option<u8>)>(&encoded)
                .expect("standard decode"),
            value
        );
    }
}
