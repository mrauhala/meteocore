# ds-bufr — Claude instructions

Read README.md for provenance and the supported subset. Keep both upstream
licenses. Do not edit generated tables to introduce national descriptors;
centre/version dispatch belongs in engine-bufr/src/decode.rs.

Numeric values use i128 mantissas: the bit reader accepts up to 64 bits, but
adding the signed reference or an increment must not wrap. Missing numeric
increments use their own width mask. Character compressed lengths are bytes.

In compressed data everything the reader consumes per element is compressed —
values, delayed replication factors, associated fields — so each reads a
six-bit increment width after its reference (#1008). Operator state (201/202/
203/204/208) resets at every uncompressed subset. Fix generated-table defects
in `tables/corrections.rs`, never in the generated files, and only from an
independent table (ecCodes `definitions/bufr/tables/0/wmo/<version>`).

Decoding work and output are bounded per message: resolution by
`MAX_RESOLVED_DESCRIPTORS` and `MAX_NESTING_DEPTH` (`descriptor.rs`), the
reader by `Limits`, so many events and decoded values per byte of section 4
(`reader.rs`), and `MAX_ASSOCIATED_FIELD_BITS` and `MAX_REDEFINED_REFERENCES`
bound the operator state a subset holds. `read_event` counts every call; anything new that yields
values counts them with `count_values` before building them. Size a change
to a limit against the real fixtures, which the constants' docs quote.

Validate format changes with independently encoded ecCodes fixtures, including
missing values, following-field alignment, and unsupported/truncated messages.
Run `cargo test -p ds-bufr -p engine-bufr` and workspace Clippy before committing.
