# Changelog

## [Unreleased]

## [0.5.1] - 2026-12-22

### Other

- update Ephemeris (#32)

## [0.5.0] - 2026-12-20

### Added

- skip store paths whose derivation sets granarySkip (#30)

## [0.4.1] - 2026-12-18

### Fixed

- mark orphan chunks in batches of chunk IDs

## [0.4.0] - 2026-12-08

### Added

- close idle database connections after five minutes

## [0.3.0] - 2026-12-07

### Added

- read the migrations from a directory at runtime
- delete finished tasks after 30 days (#20)
- evict entries from stores that exceed their maximum size
- configure how often the worker runs each task
- pause uploads while a bucket is full
- pause writes to a store whose writes keep failing
- keep new entries on probation until they are read again

### Fixed

- record reads of uploaded NAR files
- only treat whole quota phrases as a full bucket
- drain unread request bodies so clients receive early responses (#24)

### Other

- update Ephemeris (#15)
- update Ephemeris

## [0.2.1] - 2026-12-02

### Fixed

- retry chunk reads and fetch ahead when serving files

## [0.2.0] - 2026-10-30

### Other

- cover uploads while the job runs
- cover upload failures and unsettled files

## [0.1.1] - 2026-10-29
