# release-installation Specification

## Purpose

Allows operators to install a selected Skate release, including prereleases, on supported platforms using the project's release assets.

## Requirements

### Requirement: Install a specifically selected release
The installer SHALL allow an operator to select a published Skate release by its version or tag and install the matching platform asset.

#### Scenario: Install a prerelease by tag
- **WHEN** an operator selects a published prerelease tag and a matching platform asset exists
- **THEN** the installer downloads and installs the Skate asset for that tag

#### Scenario: Selected release has no matching asset
- **WHEN** an operator selects a release without an asset for the current platform
- **THEN** installation fails with an error identifying the selected release and unsupported asset

### Requirement: Default to the stable release
When no release is selected, the installer SHALL install the latest stable release and SHALL NOT select a prerelease implicitly.

#### Scenario: Install without selecting a release
- **WHEN** an operator runs the installer without a version or tag selection
- **THEN** the installer installs the latest stable Skate release
