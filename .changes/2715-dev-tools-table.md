### Notes

- External tools of local gates and CI lanes are declared once in `[workspace.metadata.dev-tools]` in the root `Cargo.toml` (ADR-1052). The tool installers, the mutation, fuzz, third-party-licenses and zizmor workflows and `make verify-local` read it through `scripts/dev_tools.py`; `verify-local` gains a `tools` gate and a drift test fails a second literal of a declared version.
