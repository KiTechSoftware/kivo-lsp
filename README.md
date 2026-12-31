# Kivo language server

The Kivo language server speaks the Language Server Protocol over standard input and output. It uses the native Rust library for parsing, resolution, schema validation and formatting. It has no dependency on the CLI.

## Build and run

Install Rust 1.96.0+, then run from the repository root.

```sh
cargo build --locked --release
```

Run `target/release/kivo-lsp` (on Windows, `kivo-lsp.exe`) as a stdio language server in an LSP client. Standard output is reserved for protocol messages. Transport errors go to standard error.

## Client configuration

Configure the client to launch the binary with no arguments and use stdio
transport. For example, the LSP initialization request can include these
initialization options and local workspace folders.

```json
{
  "initializationOptions": {
    "formatMode": "Inline",
    "limits": { "sourceBytes": 2097152 }
  },
  "workspaceFolders": [
    { "uri": "file:///path/to/project", "name": "project" }
  ]
}
```

These fields are part of the initialization parameters. Replace the example
URI with the workspace's local file URI. Omit limits to use the defaults.

## Supported operations

- Incremental document synchronisation and diagnostics from native parsing, resolution and associated schemas.
- Completion for visible declarations and statically known object members, with recovery for common incomplete expressions.
- Hover, definition, references, document symbols and workspace symbols.
- Document formatting using the Rust formatter. Standard is the default. The client can pass `initializationOptions.formatMode` as `Standard`, `Inline` or `Compact`.

Positions use UTF-16 code units. References and workspace symbols are collected from open documents. Navigation to imported public definitions also works for authorised files that are not open. The source index is syntax based and does not infer members through arbitrary computed references or array indexes. Completion uses bounded, temporary syntax recovery for incomplete documents. Formatting requires syntactically valid source.


## Resource access

Resource budgets use the Rust library's `Limits` defaults and supported
maximums. The default source budget is 1 MiB of UTF-8 and may be raised to
16 MiB. Supply a partial `initializationOptions.limits` object using the
camelCase fields in [Limits](https://github.com/KiTechSoftware/kivo-lib-rust/blob/main/src/limits.rs). Unknown,
zero or unsupported values reject initialization. The same budgets apply to
parsing, resolution, validation, formatting and imported resources.

Oversized documents publish `KIVO_SYNC`. The server retains a bounded
shadow up to the library's maximum source size and automatically resumes
analysis when incremental edits bring it within the configured budget.
After an invalid edit or a document beyond the supported maximum, the client
must send a full replacement. The VS Code client automatically sends that
replacement on return within the configured limit. Protocol frames have a
separate bounded transport ceiling.

The client supplies workspace folders or a root URI during initialization. Only local files within those directories are authorised for imports and schemas. The server uses the Rust file resolver to enforce that boundary, including canonical path checks. New open files can also be imported when their existing canonical parent directory is within a workspace root. Without a workspace root, external access is denied. Open buffers for authorised files take precedence over disk content, and direct and transitive dependent open documents are revalidated when those buffers change or close. Network resources are not fetched.

Watched-file notifications trigger revalidation of open documents. The VS Code
client watches .kivo, .json and .lock files. No lockfile format is interpreted.

## Development and tests

```sh
cargo fmt -- --check --style-edition 2021
cargo clippy --locked --all-targets -- -D warnings -A clippy::collapsible_if
cargo test --locked --all-targets
```

Protocol tests launch the server as a separate process and exchange framed JSON-RPC messages. The CI workflow runs these checks on pull requests and pushes to main across Linux, Windows and macOS.
