// Copyright 2026 Joseph Anthony Abbott III
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! [`Limits`]: the sizes every decoder and query checks before it allocates.

const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;

/// Size, depth, and count limits passed to every decoder and every query. Each declared size is
/// checked against its limit, and against the input that remains, before anything is
/// allocated.
///
/// New limits may be added in any release, so build one from [`Limits::default`] and change
/// the fields you need:
///
/// ```
/// use softshell_core::limits::Limits;
///
/// let mut limits = Limits::default();
/// limits.max_depth = 16;
/// assert_eq!(limits.max_string_bytes, 16 * 1024 * 1024);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Limits {
    /// Deepest nesting of arrays and objects in JSON, SDOC, keycode, and query documents.
    /// Default 64.
    pub max_depth: usize,
    /// Largest document: JSON text, an SDOC document, or one line of an import file.
    /// Default 16 MiB.
    pub max_document_bytes: usize,
    /// Longest string or byte string in JSON and SDOC. Default 16 MiB.
    pub max_string_bytes: usize,
    /// Most entries in one array or object. Default 1,000,000.
    pub max_entries: usize,
    /// Longest key, in keycode and in the storage engine. Default 8 KiB.
    pub max_key_bytes: usize,
    /// Largest block after decompression (SLZ blocks). Default 32 MiB, so an SST block that
    /// holds one document of `max_document_bytes`, with its key and the block's framing, still
    /// decompresses.
    pub max_decompressed_bytes: usize,
    /// Deepest graph traversal or shortest-path search a caller may ask for. Default 32.
    pub max_traversal_depth: usize,
    /// Most nodes one graph traversal or shortest-path search may visit. Default 1,000,000.
    pub max_visited_nodes: usize,
    /// Most results a query gathers in memory, such as a sort without an index.
    /// Default 100,000.
    pub max_results: usize,
}

impl Default for Limits {
    /// The defaults in the "Limits" table of `docs/subsystems/core.md`.
    fn default() -> Self {
        Self {
            max_depth: 64,
            max_document_bytes: 16 * MIB,
            max_string_bytes: 16 * MIB,
            max_entries: 1_000_000,
            max_key_bytes: 8 * KIB,
            max_decompressed_bytes: 32 * MIB,
            max_traversal_depth: 32,
            max_visited_nodes: 1_000_000,
            max_results: 100_000,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_spec() {
        // A struct literal, so a field added later fails to compile here until its default is
        // checked too.
        assert_eq!(
            Limits::default(),
            Limits {
                max_depth: 64,
                max_document_bytes: 16_777_216,
                max_string_bytes: 16_777_216,
                max_entries: 1_000_000,
                max_key_bytes: 8_192,
                max_decompressed_bytes: 33_554_432,
                max_traversal_depth: 32,
                max_visited_nodes: 1_000_000,
                max_results: 100_000,
            }
        );
    }

    /// The largest SST data block that holds a single entry, for the given key and value
    /// sizes, with every framing field at its widest. It follows "SST files" in
    /// `docs/subsystems/storage-engine.md` and the keyspace prefix in
    /// `docs/subsystems/transactions.md`; roadmap task M3.4 builds that format.
    fn largest_one_entry_block(user_key_bytes: usize, value_bytes: usize) -> Option<usize> {
        /// The 4-byte big-endian keyspace prefix that the facade adds to every key.
        const KEYSPACE_PREFIX: usize = 4;
        /// The internal key's trailer: sequence number and kind.
        const INTERNAL_KEY_TRAILER: usize = 8;
        /// Shared prefix length, unshared key length, and value length, each a varint of at
        /// most 10 bytes.
        const ENTRY_VARINTS: usize = 3 * 10;
        /// One restart offset and the restart count, each a `u32`.
        const RESTARTS: usize = 2 * 4;
        /// The compression type and the masked CRC-32C.
        const BLOCK_TRAILER: usize = 5;

        [
            KEYSPACE_PREFIX,
            INTERNAL_KEY_TRAILER,
            ENTRY_VARINTS,
            RESTARTS,
            BLOCK_TRAILER,
            value_bytes,
        ]
        .into_iter()
        .try_fold(user_key_bytes, usize::checked_add)
    }

    #[test]
    fn default_limits_let_a_maximum_document_decompress() {
        let limits = Limits::default();
        let block = largest_one_entry_block(limits.max_key_bytes, limits.max_document_bytes);
        assert_eq!(block, Some(16_785_463));
        assert!(
            block.is_some_and(|bytes| bytes <= limits.max_decompressed_bytes),
            "{block:?} > {}",
            limits.max_decompressed_bytes
        );
    }
}
