# Third-party notices

Use Python 3.11+ (standard library) and the workspace Rust toolchain. From
the repository root, after changing dependencies:

```sh
cargo fetch --locked
python3 scripts/generate_third_party_notices.py --write
python3 scripts/generate_third_party_notices.py --check
python3 -B -m unittest discover -s scripts -p test_third_party_notices.py -v
```

Only the fetch needs network access on a cold cache. Both generator modes
run `cargo metadata --locked --offline --all-features --format-version 1`
without a platform filter. The generator compares name, version and source
against `Cargo.lock` before reading each resolved package directory. Path
dependencies are excluded. `--check` never rewrites the file: exit 1 means
drift, exit 2 means a missing input, inconsistent metadata or an override
that needs review. The `third-party-notices` workflow runs these tests and
the offline check on pull requests touching the inputs or output.

## Reviewing a dependency change

- Part I lists the repository (or homepage or crates.io page), the manifest
  license and any license election. For plain alternatives, including the
  legacy Cargo `/` syntax, the preference is MIT, BSD-2-Clause, BSD-3-Clause,
  then Apache-2.0. Compound terms are retained. Check the election and
  copyright lines against the new source, particularly for bundled libraries.
- Part II stores byte-identical texts once. Bracketed labels are the first
  16 hex digits of the file's SHA-256. Files with different line endings or
  copyright lines are intentionally distinct. Package license files, Cargo's
  `license-file`, notice files, and nested third-party licenses are included.
  Source headers can supply additional credits. Cargo authors are a fallback,
  not an assertion of copyright ownership.
- Review `overrides.toml` by **exact name and version**. `missing` is only
  for a package without a standalone license file. Verify its manifest
  terms before approving a standard text. Use `header` for a license embedded
  in source, or `supplement` with a reason for an incomplete file. A pointer
  such as `../LICENSE` is not a grant. Keep the packaged file as well as the
  missing terms. Remove obsolete entries; unused overrides fail generation.
- Named fallback texts are the repository `LICENSE` (Apache-2.0) and the
  SPDX templates here, carried forward from the original Part II, with a
  generic ISC template. Compare changes with the [SPDX license list](https://spdx.org/licenses/).
  `additional.txt` retains non-Cargo notices for local modifications, themes
  and source ports. Edit these inputs, not `THIRD-PARTY-NOTICES` itself.
