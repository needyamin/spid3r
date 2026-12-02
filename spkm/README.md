# spkm — Spid3r Package Manager (Bundled Core)

This directory contains the vendored core `.mt` sources of **SPKM** (the
self-hosted Spid3r Package Manager, upstream:
https://github.com/spid3r-spkg/spkg, MIT licensed), bundled so the Spid3r
toolchain release pipeline (`tools/release/release_selfhost.sh`,
`.github/workflows/release.yml`, `packaging/nsis/spid3r.nsi`,
`packaging/msix/AppxManifest.xml.in`, and `install.sh`) builds and installs
`spkm` and `spkm-gui` hermetically across Windows, Linux, and macOS.

To refresh from a local standalone checkout of `SPID3R Package Manager`:

```bash
bash tools/release/sync_spkm.sh "/path/to/SPID3R Package Manager"
```
