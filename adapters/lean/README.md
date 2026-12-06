# Lean 4 adapter

Build the standalone sidecar and register its absolute executable path with `sace-server`.

```sh
cargo build --manifest-path adapters/lean/Cargo.toml
sace-server repo add-adapter --id my-repo --adapter lean=/absolute/path/to/sace-adapter-lean
```

The adapter imports UTF-8 Lean modules and preserves unrecognized source regions during projection.
Theorem and lemma contracts contain the statement. Definition contracts conservatively include the
body because reduction can affect downstream terms. Dependency edges are lexical approximations.
The server still asks Lake to elaborate edited modules and their imports.

The sidecar uses the project's Lean toolchain through Elan or the executable search path. It
keeps a private mirror and reuses its Lake build artifacts for subsequent checks. The sidecar
rejects explicit proof holes and axiom declarations in edited regions and asks Lake to treat
warnings as errors.

```sh
cargo test --manifest-path adapters/lean/Cargo.toml
```

Run the HTTP SGP fixture with local builds of the server and sidecar.

```sh
python3 adapters/lean/tests/sgp_e2e.py \
  --server /absolute/path/to/sace-server \
  --adapter /absolute/path/to/sace-adapter-lean
```
