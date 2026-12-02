# Tasks

## 1. Select and install Skate releases

- [x] 1.1 Make the Skate installer reliably select the requested tagged release and platform asset, and verify it rejects missing releases/assets without modifying the installed binary.
- [x] 1.2 Document installing a prerelease with an explicit version/tag and confirm the documented command targets that release while the default command remains stable.
- [x] 1.3 Add installer checks or tests for explicit prerelease selection, stable default selection, and missing platform assets; run the focused verification.

## 2. Match node skatelet to the CLI release

- [x] 2.1 Add GitHub release lookup by exact tag and skatelet asset selection, and verify lookup succeeds for a matching prerelease and reports missing release/assets clearly.
- [x] 2.2 Update `skate upgrade node` to use the running CLI version for downloaded skatelet selection while preserving the local binary override; verify the selected release and override behavior.
- [x] 2.3 Add or update tests for prerelease match, unavailable matching assets without fallback, and local binary bypass; run focused Rust tests.
- [x] 2.4 Document the matching-version behavior and local binary override in the upgrade instructions; verify examples match the CLI behavior.

## 3. Integration verification

- [x] 3.1 Run OpenSpec validation and the relevant installer and Rust checks together; resolve failures and confirm all specified scenarios are covered.
