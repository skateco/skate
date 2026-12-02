# Design

## Context

See proposal.md for motivation and specs/release-installation/spec.md plus specs/node-upgrades/spec.md for behavior. The shell installers already accept `VERSION` and use the GitHub release-by-tag endpoint when set; without it they query `releases/latest`, which excludes prereleases. The Rust release client also queries only `releases/latest`. `skate upgrade node` currently uses that stable release lookup even when the running CLI has a different version. The local skatelet binary option bypasses release lookup.

## Goals / Non-Goals

**Goals:**

- Make the existing explicit version/tag install path discoverable for prerelease use and ensure asset selection is scoped to the requested release.
- Resolve the node's skatelet from the same release version embedded in the running CLI.
- Keep release lookup and asset failures visible and prevent silent cross-version installation.

**Non-Goals:**

- Automatically move users from stable to prerelease releases.
- Add a prerelease channel, version selector UI, or an automatic CLI self-updater.
- Change the local `--skatelet-binary` development override or node convergence behavior.

## Decisions

### Use exact GitHub release tags for requested versions

The installer scripts should continue to use an explicit version/tag to query GitHub's release-by-tag endpoint, and the documentation should show a prerelease tag example. With no selection they should continue querying `releases/latest`. Asset lookup must find the expected platform-specific Skate archive within that release response and fail clearly if absent.

Alternative considered: list all releases and choose the newest prerelease. This hides which build is installed and adds channel semantics that the request does not require.

### Resolve skatelet from the CLI's embedded version

Add a release lookup path that fetches the GitHub release for the running CLI's exact version and selects the node-platform skatelet asset. Have both `skate upgrade node` and `skate create node` use the exact-version lookup, and remove the latest-stable lookup, which nothing else uses. An explicit local binary continues to bypass network lookup.

Alternative considered: use the latest stable skatelet for all CLI versions. This can mix protocol and node behavior across builds, especially when testing prereleases. Falling back to stable when the exact asset is missing also masks a publishing error and violates the requested version match.

### Validate selection and download failures before installation

Release lookup should reject missing tags and platform assets with context naming the version and platform. Existing staged-binary checksum verification remains the boundary before replacing the installed node binary. Installer scripts should fail on missing assets and unsuccessful downloads rather than continuing with an empty or unrelated archive.

Alternative considered: leave current shell behavior unchanged beyond documenting `VERSION`. Explicit failure gives operators a clear result when a prerelease was published without all expected artifacts.

## Risks / Trade-offs

- [A release may omit a platform's skatelet archive] → Fail before node installation and identify the release and platform; operators can build and pass a local skatelet binary.
- [A development CLI version may not correspond to a published GitHub tag] → Explain the exact missing release and retain the local binary override for development builds.
- [Installer scripts are consumed through curl-to-shell commands] → Keep stable as the no-argument default and make prerelease installation opt-in through an explicit tag.

## Migration Plan

No data migration is required. Existing installer invocations without `VERSION` continue to select latest stable; existing invocations with `VERSION` continue to select the named tag. Node upgrades will begin requiring the matching published release asset when no local binary is provided. If that release is unavailable, the operator can retry with a local `--skatelet-binary` built for the node platform.
