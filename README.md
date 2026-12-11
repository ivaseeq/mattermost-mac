# Mattermost Mac

An independent macOS client for Mattermost, built with SwiftUI and AppKit.
The application targets macOS 15 and later. This project is developed independently of Mattermost, Inc.

## Development

Build the executable with `swift build` and run its tests with `swift test`.
Build a release app bundle and its SHA-256 checksum with `scripts/package-app`.
The package pins MattermostSwift to version 0.1.0. The app and SDK use the MIT license.

## Integration tests

The fixture runs Mattermost Team Edition and PostgreSQL in an isolated Docker Compose
project. It binds a random loopback port and creates two synthetic users in one team.
Run these commands from the repository root with Docker Compose and Python 3 available.

```sh
mkdir -p tmp
python3 integration/fixture.py up local tmp/fixture.env
(
    . tmp/fixture.env
    swift test
)
python3 integration/fixture.py down local tmp/fixture.env
```

Use a unique project suffix and environment file for each parallel run. The environment
file contains disposable test credentials. Teardown removes the fixture containers and
their volumes.
