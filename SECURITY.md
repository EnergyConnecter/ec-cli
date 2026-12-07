# Security policy

## Reporting a vulnerability

Email **security@energyconnecter.ai** with the details and, if you can, steps to reproduce. Do not open a
public issue for a vulnerability.

In scope: the `ec` binary, its installer (`install.sh`), the release workflow and the Homebrew formula.
Out of scope: the Energy Connect web application and API, which are reported through the same address but
handled separately.

## Supported versions

Only the latest release receives fixes.

## Checking a release

Every release archive has a build-provenance attestation. `gh attestation verify <archive> --repo
EnergyConnecter/ec-cli` proves it was built by this repository's release workflow. `SHA256SUMS` only detects a
corrupt download.
