# Changelog

## [Unreleased]

## [0.1.5] - 2026-12-27

### Changed

- Update calf-granary-client to 0.5.1

### Other

- move the repository to git.inomo.app/infra (#1)

## [0.1.4] - 2026-12-20

### Changed

- Update calf-granary-client to 0.5.0

## [0.1.3] - 2026-12-18

## [0.1.2] - 2026-12-07

### Changed

- Update calf-granary-client to 0.3.0

### Other

- update Ephemeris (#15)

## [0.1.1] - 2026-12-02

### Fixed

- show the cause of errors in the action
- retry the client download
- read the public caches when the client download fails

## [0.1.0] - 2026-10-30

### Added

- add the CI action
- read anonymously when the job has no ID token
- let the action read private caches and push only to writable ones
- download the matching client in the action
- verify the client against the pinned digest
- upload from the action while the job runs

### Changed

- Update calf-granary-client to 0.2.0

### Fixed

- keep the hashserv token out of the BitBake configuration
- upload only finished files and keep going after failures

### Other

- rename the action metadata to action.yaml
- read only the ID token variables in the action
- format the action with Prettier
- release the action as its own unit
- pin the client digests in the action
