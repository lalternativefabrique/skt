# skt — skalpai toolchain

A standalone Rust toolchain/version manager: given `<tool>@<version>` and a
target platform, it resolves the version, downloads the artifact, verifies its
sha256, extracts it into a content cache, and reports the resulting binary path
as machine-readable JSON. It is the version manager behind `sklp`, which
bakes it into its runner images so a toolchain installs without a Rust build.

## Step 1 scope

Engine skeleton plus one backend end-to-end: **go** (the Go runtime, ported
from sklp's `tools/golang.go` manifest parser). What works today:

```
skt resolve go@1.25.5 --json
skt install go@1.25.5 --json
```

`install` downloads `go<version>.<os>-<arch>.tar.gz` from go.dev/dl, verifies
the sha256 against the `go.dev/dl/?mode=json&include=all` manifest, extracts to
`<cache>/go/<resolved>/<os>-<arch>/`, and prints:

```json
{"tool":"go","requested":"1.25.5","resolved":"1.25.5",
 "bin_dir":".../go/bin","bin":".../go/bin/go","cached":false}
```

A warm cache (marker `.skt-bin` present) skips all network and returns
`"cached":true`.

The cache root defaults to `$XDG_CACHE_HOME/skt`, else `~/.cache/skt`; override
with `--cache-dir`.

## Architecture

- `engine/` — shared, backend-agnostic work: `http` (synchronous `ureq`, no
  async runtime), `checksum` (streaming sha256 + constant-time verify),
  `extract` (tar.gz today, extensible enum for xz/zip later), `cache`
  (`<tool>/<resolved>/<os>-<arch>/` layout + marker), `reporter` (stable JSON),
  `platform` (host OS/arch detection and normalization to GOARCH-style tokens).
- `backends/` — the `Backend` trait (`resolve_version`, `artifact`,
  `locate_exe`) and the `go` backend. New backends register in `lookup`.
- `cli.rs` — clap v4 derive CLI; `lib.rs` — library surface for tests.

Not in step 1: TOML/declarative tools, node/python/rust/go-install backends,
zip/xz, WASM, sklp integration.

## Build / test / run

```bash
cargo build
cargo test                 # offline; the network install test is #[ignore]
cargo test -- --ignored    # exercises the real go.dev download
cargo clippy -- -D warnings
cargo fmt --check
cargo run -- install go@1.25.5 --json
```

Toolchain: stable channel only (never nightly), edition 2021, MSRV 1.81.

## License

skt is under the [MIT License](LICENSE). The binary contains third-party crates
under other licenses: `skt licenses` prints them, and
[THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES) lists them. After changing a
dependency, refresh that file with `UPDATE_NOTICES=1 cargo test --test notices`.
