# Packaged third-party notices

The package scripts run the notice collector with Python 3 and the same
locked Cargo workspace used to build Postroom. The collector uses the
target-specific default-feature normal dependency graph, excluding
development, build and procedural macro tools. Operating system libraries
are provided separately by each platform. The package input should be the
binary built from this workspace with the default features.

The offline collector verifies registry archives already available in Cargo's
cache against `Cargo.lock`. It copies the original notice bytes, groups
identical texts and records each referenced crate and version. It uses the
existing royalty-free notice for the pinned Slint runtime. The standalone
`emojis.txt` includes the three original license texts from `emojis 0.9.1`.

Some crates publish a license declaration without its original notice files.
The entries in `upstream/manifest.json` are keyed by crate name and version.
Each entry records the exact `.cargo_vcs_info.json` revision, the Cargo
manifest's license expression and the original file URLs at that revision.
Those URLs map to reviewed SHA-256 values, and each unique original is stored
once under `upstream/texts/` by digest. The collector verifies the repository,
revision, declaration and bytes against the pinned crate and the manifest.
The pinned `dispatch 0.2.0` upstream tree declares MIT and author attribution
in `Cargo.toml` and contains no separate license file. The bundle includes that
original manifest and labels it as a declaration. The pinned `objc2` notices
also include upstream's explanation of its relationship to the Apple SDKs.

Missing originals, changed declarations and hash mismatches stop creation
of the current package. A license inventory is evidence for reviewing
distribution obligations, including source availability where applicable.

## Verifying archived notices and updating pins

Package verification uses the target SHA-256 in `notices-sha256.json`.
This works offline with Python alone, including after extracting an archive
on a machine without a Cargo cache or compiler. Building a package still
regenerates the notice payload from the locked originals and requires it to
match this pin before moving the archive into the distribution directory.

When dependencies, original notices or the bundle format change, regenerate
each affected target with a complete isolated offline Cargo cache. Set
`scratch` to an existing isolated output directory. For Apple Silicon macOS:

```sh
python3 slint-client/scripts/third-party-notices.py --target aarch64-apple-darwin \
  --output "$scratch/THIRD-PARTY-NOTICES.txt"
```

Review the changes in the crate inventory, license declarations and original
text against the previous bundle. Then compute the SHA-256 of the reviewed
bytes, update the matching target entry explicitly, and run the matching
`--check` and package verification. Do not replace a pin with the hash of an
unverified archive.
