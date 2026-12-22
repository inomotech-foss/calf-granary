# Changelog

## [Unreleased]

## [0.5.1] - 2026-12-22

## [0.5.0] - 2026-12-20

### Added

- skip store paths whose derivation sets granarySkip (#30)

## [0.4.1] - 2026-12-18

## [0.4.0] - 2026-12-08

## [0.3.0] - 2026-12-07

### Added

- pause uploads while a bucket is full
- pause writes to a store whose writes keep failing

### Fixed

- only treat whole quota phrases as a full bucket

### Other

- update Ephemeris (#15)

## [0.2.1] - 2026-12-02

## [0.2.0] - 2026-10-30

### Added

- add a client command that uploads while the build runs

### Fixed

- upload only finished files and keep going after failures
- recover from paths and files that vanish during the job

### Other

- stream uploads instead of collecting them
- cover upload failures and unsettled files

## [0.1.1] - 2026-10-29
