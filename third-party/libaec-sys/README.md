# libaec-sys

[![docs](https://docs.rs/libaec-sys/badge.svg)](https://docs.rs/libaec-sys)
[![Crates.io](https://img.shields.io/crates/v/libaec-sys)](https://crates.io/crates/libaec-sys)

This crate provides low-level bindings to [Adaptive Entropy Coding library (libaec)](https://gitlab.dkrz.de/k202009/libaec).

The description of libaec is as follows:

> Libaec provides fast lossless compression of 1 up to 32 bit wide
> signed or unsigned integers (samples). The library achieves best
> results for low entropy data as often encountered in space imaging
> instrument data or numerical model output from weather or climate
> simulations. While floating point representations are not directly
> supported, they can also be efficiently coded by grouping exponents
> and mantissa.
>
> ## Scope
>
> Libaec implements extended
> [Golomb-Rice](http://en.wikipedia.org/wiki/Golomb_coding) coding as
> defined in the CCSDS recommended standard [121.0-B-3][1]. The library
> covers the adaptive entropy coder and the preprocessor discussed in
> sections 1 to 5.2.6 of the [standard][1].
>
> [1]: https://public.ccsds.org/Pubs/121x0b3.pdf

## License

This project is licensed under either of

 * Apache License, Version 2.0 (See [LICENSE-APACHE](LICENSE-APACHE)
   or http://www.apache.org/licenses/LICENSE-2.0), and
 * MIT license (See [LICENSE-MIT](LICENSE-MIT) or
   http://opensource.org/licenses/MIT)

at your option.

`SPDX-License-Identifier: Apache-2.0 OR MIT`

## Provenance in MeteoCore

This directory is MeteoCore's copy of libaec-sys. The crates.io release,
libaec-sys 0.1.3 of December 2025, bundles libaec 1.1.4; this copy builds
libaec 1.1.8, for the decoder fixes in 1.1.6–1.1.8 (libaec's
[CHANGELOG](https://github.com/Deutsches-Klimarechenzentrum/libaec/blob/v1.1.8/CHANGELOG.md)).
The root `Cargo.toml` patches crates.io's `libaec-sys` with it
(`[patch.crates-io]`), so engine-grib and the `grib` crate's CCSDS decoder
link the same libaec. It is not a workspace member.

- **The crate**: libaec-sys 0.1.3 as published on crates.io, from
  [noritada/aecoder-rs](https://github.com/noritada/aecoder-rs), directory
  `libaec-sys`, commit `c0b521e892e1e76fd91063deebbe2a168129905c` (the
  published crate's `.cargo_vcs_info.json`). `Cargo.toml` is the published
  crate's original manifest with comments added, the version given the build
  metadata `+libaec-1.1.8`, and no `exclude` list, since it is not
  published. `src/lib.rs`, the licence files and this README above this
  section are unchanged. The crate's licence is MIT OR Apache-2.0; libaec's
  own is BSD-2-Clause, [libaec-1.1.8/LICENSE.txt](libaec-1.1.8/LICENSE.txt).
- **libaec**: release v1.1.8 of
  [Deutsches-Klimarechenzentrum/libaec](https://github.com/Deutsches-Klimarechenzentrum/libaec),
  mirrored at [gitlab.dkrz.de/dkrz-sw/libaec](https://gitlab.dkrz.de/dkrz-sw/libaec):
  tag commit `f495d5328a6bc17f93356c4784ef0065f3c4806e`, release tarball
  `libaec-1.1.8.tar.gz`, SHA-256
  `660dc7cef65e1749a773439e39b25a7a6cee8f4c6d9739409dea037fac8ff4c7`.
  `libaec-1.1.8/` is that tarball's content without the autotools files,
  which the CMake build does not read and the crates.io crate does not ship
  either: `configure`, `aclocal.m4`, `config/`, `m4/`, the three
  `Makefile.in` and the pre-generated `include/libaec.h`, which CMake writes
  from `include/libaec.h.in`. Also left out are libaec's own tests, its
  fuzzing target and its `data/` directory of test and benchmark data, which
  the build never uses (`BUILD_TESTING=OFF`, `AEC_FUZZING` off). Every other
  file is as released.
- **build.rs**, changed from the crates.io crate: it builds `libaec-1.1.8`,
  only the static libraries (`BUILD_SHARED_LIBS=OFF`), not libaec's own tests
  (`BUILD_TESTING=OFF`), and installs them in `lib` on every platform
  (`CMAKE_INSTALL_LIBDIR=lib`, never `lib64`). It reruns when anything under
  `libaec-1.1.8/` changes.

### Updating libaec

1. Download the release tarball from the libaec repository's releases and
   check its SHA-256.
2. Extract it here as `libaec-<version>/`, leaving out the files listed
   above, and remove the old directory.
3. Set `LIBAEC_DIR` in `build.rs`, and the build metadata of `Cargo.toml`'s
   `version`, to the new version. Then refresh the lock file entry with
   `cargo update -p libaec-sys`, and check that it changed nothing else.
4. Read the release's CHANGELOG for CMake and API changes: the static
   library's name and install directory, and `include/libaec.h.in`, which
   bindgen reads.
5. Run engine-grib's CCSDS tests: `cargo test -p engine-grib ccsds`.
6. Update this section and the version `crates/engine-grib/CLAUDE.md` names.
